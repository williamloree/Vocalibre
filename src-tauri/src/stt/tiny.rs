//! tinyasr inference: small models, processor only. One recognizer file per
//! group of languages; tinylid picks the language when it is not set.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Instant;

use tinyasr::{lid, Files, Models, Transcription, DEFAULT_BEAM};

use super::whisper::{SttError, TranscribeOptions, Transcript};

/// File names in the manifest; the other files are recognizers.
const LANGUAGE_ID: &str = "tinylid.bin.gz";
const VAD: &str = "silero_vad.onnx.gz";
/// More threads gain nothing on a dictation (measured: 4 as fast as 8).
const AUTO_THREADS: usize = 4;

pub struct Tiny {
    recognizers: Vec<Models>,
    lid: lid::Model,
    threads: usize,
}

impl Tiny {
    pub fn load(paths: &[PathBuf]) -> Result<Self, SttError> {
        let named = |name: &str| {
            paths
                .iter()
                .find(|p| p.ends_with(name))
                .ok_or_else(|| SttError::Load(format!("{name} missing from the manifest")))
        };
        let err = |e: &str| SttError::Load(e.to_string());
        let vad = unzip(named(VAD)?)?;
        let mut lid = lid::Model::from_bytes(&unzip(named(LANGUAGE_ID)?)?).map_err(err)?;
        lid.set_vad(&vad).map_err(err)?;
        let mut recognizers = Vec::new();
        for path in paths {
            if path.ends_with(VAD) || path.ends_with(LANGUAGE_ID) {
                continue;
            }
            let asr = unzip(path)?;
            recognizers.push(
                Models::load(Files {
                    asr: &asr,
                    vad: &vad,
                })
                .map_err(err)?,
            );
        }
        Ok(Self {
            recognizers,
            lid,
            threads: 1,
        })
    }

    pub fn transcribe(
        &mut self,
        audio: &[f32],
        opts: &TranscribeOptions,
    ) -> Result<Transcript, SttError> {
        let t = Instant::now();
        self.set_threads(opts.threads);
        let done = |text, language| Transcript {
            text,
            language,
            inference_ms: t.elapsed().as_millis() as u64,
        };
        let language = match &opts.language {
            Some(l) => l.clone(),
            None => {
                let all: Vec<&str> = self.recognizers.iter().flat_map(Models::langs).collect();
                match self.lid.detect(audio, &all) {
                    Some((l, _)) => l,
                    // No speech.
                    None => return Ok(done(String::new(), None)),
                }
            }
        };
        let model = self
            .recognizers
            .iter()
            .find(|m| m.langs().contains(&language.as_str()))
            .ok_or_else(|| {
                SttError::Inference(format!("this model does not know the language {language}"))
            })?;
        let beam = match opts.beam_size {
            0 => DEFAULT_BEAM,
            n => n as usize,
        };
        let mut run = Transcription::new(model, &language, beam).map_err(SttError::Inference)?;
        run.set_context_phrases(&phrases(&opts.prompt), 0.0);
        run.push(audio);
        run.finish();
        let mut text = String::new();
        for word in run.by_ref().flatten() {
            if !word.join && !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&word.text);
        }
        let language = (!text.is_empty()).then_some(language);
        Ok(done(text, language))
    }

    /// `configured`: 0 = automatic. The thread pools are only rebuilt on a change.
    fn set_threads(&mut self, configured: u32) {
        let threads = match configured {
            0 => std::thread::available_parallelism().map_or(1, |n| n.get().min(AUTO_THREADS)),
            n => n as usize,
        };
        if threads != self.threads {
            self.threads = threads;
            self.lid.set_threads(threads);
            for m in &mut self.recognizers {
                m.set_threads(threads);
            }
        }
    }
}

/// The custom vocabulary as separate words or expressions.
fn phrases(vocabulary: &str) -> Vec<&str> {
    vocabulary
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect()
}

fn unzip(path: &Path) -> Result<Vec<u8>, SttError> {
    let err = |e: std::io::Error| SttError::Load(format!("{}: {e}", path.display()));
    let file = std::fs::File::open(path).map_err(err)?;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(std::io::BufReader::new(file))
        .read_to_end(&mut out)
        .map_err(err)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::manifest::{Engine, Manifest};

    #[test]
    fn vocabulary_is_split_into_phrases() {
        assert_eq!(
            phrases(" GitHub, pull request;\nStripe,, "),
            ["GitHub", "pull request", "Stripe"]
        );
        assert!(phrases("").is_empty());
    }

    #[test]
    fn manifest_has_the_files_the_engine_looks_for() {
        let m = Manifest::embedded().unwrap();
        for model in m.models.iter().filter(|m| m.engine == Engine::Tinyasr) {
            for name in [VAD, LANGUAGE_ID] {
                assert!(model.files().any(|f| f.file_name == name), "{name}");
            }
        }
    }
}
