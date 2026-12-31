pub mod download;
pub mod manifest;

use std::path::Path;

use manifest::{HardwareClass, Manifest, ModelInfo, RemoteFile};

/// Present with the expected size. The full SHA-256 is checked when
/// downloading; this cheaply catches truncated or partial copies.
pub fn is_installed(dir: &Path, file: &RemoteFile) -> bool {
    std::fs::metadata(dir.join(&file.file_name)).is_ok_and(|m| m.is_file() && m.len() == file.size)
}

/// Every file of the model is there.
pub fn is_model_installed(dir: &Path, model: &ModelInfo) -> bool {
    model.files().all(|f| is_installed(dir, f))
}

/// Usable models, in manifest order. None without the VAD model: dictation
/// never runs without it.
pub fn installed<'a>(manifest: &'a Manifest, dir: &Path) -> Vec<&'a ModelInfo> {
    if !is_installed(dir, &manifest.vad) {
        return Vec::new();
    }
    manifest
        .models
        .iter()
        .filter(|m| is_model_installed(dir, m))
        .collect()
}

/// What downloading `model` fetches: its missing files and the VAD. The first
/// download also brings the processor model, so that turning the graphics
/// card off later works right away.
pub fn missing_files(manifest: &Manifest, dir: &Path, model: &ModelInfo) -> Vec<RemoteFile> {
    let cpu = manifest
        .recommended(HardwareClass::CpuStrong)
        .filter(|m| m.id != model.id && installed(manifest, dir).is_empty());
    std::iter::once(&manifest.vad)
        .chain(model.files())
        .chain(cpu.into_iter().flat_map(ModelInfo::files))
        .filter(|f| !is_installed(dir, f))
        .cloned()
        .collect()
}

/// The model recommended for `class`, if it is installed and knows `language`
/// (a code or `auto`).
pub fn installed_for(
    manifest: &Manifest,
    dir: &Path,
    class: HardwareClass,
    language: &str,
) -> Option<String> {
    installed(manifest, dir)
        .into_iter()
        .find(|m| m.recommended_for.contains(&class))
        .filter(|m| language == "auto" || m.supports_language(language))
        .map(|m| m.id.clone())
}

/// The preferred model if usable, otherwise the first installed one.
pub fn pick(manifest: &Manifest, dir: &Path, preferred: Option<&str>) -> Option<String> {
    let installed = installed(manifest, dir);
    preferred
        .and_then(|id| installed.iter().find(|m| m.id == id))
        .or(installed.first())
        .map(|m| m.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Embedded manifest with 3-byte sizes, and an empty directory.
    fn setup() -> (Manifest, tempfile::TempDir) {
        let mut m = Manifest::embedded().unwrap();
        m.vad.size = 3;
        for model in &mut m.models {
            model.file.size = 3;
            for f in &mut model.extra_files {
                f.size = 3;
            }
        }
        (m, tempfile::tempdir().unwrap())
    }

    fn file(m: &Manifest, id: &str) -> String {
        m.get(id).unwrap().file.file_name.clone()
    }

    #[test]
    fn nothing_is_installed_without_the_vad() {
        let (m, dir) = setup();
        let base = file(&m, "whisper-base-q5_1");
        std::fs::write(dir.path().join(base), b"abc").unwrap();
        assert!(installed(&m, dir.path()).is_empty());
        assert_eq!(pick(&m, dir.path(), None), None);
    }

    #[test]
    fn wrong_size_is_not_installed() {
        let (m, dir) = setup();
        std::fs::write(dir.path().join(&m.vad.file_name), b"abcd").unwrap();
        assert!(!is_installed(dir.path(), &m.vad));
    }

    fn install(m: &Manifest, dir: &Path, id: &str) {
        for f in std::iter::once(&m.vad).chain(m.get(id).unwrap().files()) {
            std::fs::write(dir.join(&f.file_name), b"abc").unwrap();
        }
    }

    #[test]
    fn a_model_needs_all_its_files() {
        let (m, dir) = setup();
        install(&m, dir.path(), "tinyasr-western");
        assert_eq!(installed(&m, dir.path()).len(), 1);
        let extra = &m.get("tinyasr-western").unwrap().extra_files[0];
        std::fs::remove_file(dir.path().join(&extra.file_name)).unwrap();
        assert!(installed(&m, dir.path()).is_empty());
    }

    #[test]
    fn first_download_brings_the_processor_model() {
        let (m, dir) = setup();
        let turbo = m.get("whisper-large-v3-turbo-q5_0").unwrap();
        let tiny = m.get("tinyasr-western").unwrap();
        let base = m.get("whisper-base-q5_1").unwrap();
        let count = |model| missing_files(&m, dir.path(), model).len();
        assert_eq!(count(turbo), 2 + tiny.files().count());
        assert_eq!(count(tiny), 1 + tiny.files().count());
        install(&m, dir.path(), &turbo.id);
        assert_eq!(count(turbo), 0);
        assert_eq!(count(base), 1);
    }

    #[test]
    fn installed_for_needs_the_model_and_the_language() {
        let (m, dir) = setup();
        let cpu = |lang| installed_for(&m, dir.path(), HardwareClass::CpuStrong, lang);
        assert_eq!(cpu("auto"), None);
        install(&m, dir.path(), "tinyasr-western");
        assert_eq!(cpu("auto").as_deref(), Some("tinyasr-western"));
        assert_eq!(cpu("fr").as_deref(), Some("tinyasr-western"));
        assert_eq!(cpu("ja"), None);
    }

    #[test]
    fn pick_prefers_the_setting_then_manifest_order() {
        let (m, dir) = setup();
        for f in [
            m.vad.file_name.clone(),
            file(&m, "whisper-base-q5_1"),
            file(&m, "whisper-small-q5_1"),
        ] {
            std::fs::write(dir.path().join(f), b"abc").unwrap();
        }
        let p = dir.path();
        assert_eq!(
            pick(&m, p, Some("whisper-base-q5_1")).as_deref(),
            Some("whisper-base-q5_1")
        );
        // Small comes before base in the manifest.
        assert_eq!(pick(&m, p, None).as_deref(), Some("whisper-small-q5_1"));
        assert_eq!(
            pick(&m, p, Some("whisper-large-v3-turbo-q5_0")).as_deref(),
            Some("whisper-small-q5_1")
        );
    }
}
