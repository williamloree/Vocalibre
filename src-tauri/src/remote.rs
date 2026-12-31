//! Remote microphone: another device on the local network (a small screen
//! with a microphone, a phone) records and sends the audio, which is then
//! transcribed and pasted like a dictation made here. Off by default and
//! guarded by a random code, since the text lands in the active window.
//!
//! `POST /dictate` with the header `X-Code: <code>` and, as body, raw
//! 16 kHz mono signed 16-bit little-endian PCM. The response is the text
//! (200), or an error: 400 malformed, 403 wrong code, 409 busy, 413 too long.
//! `POST /key/copy`, `/key/paste`, `/key/enter` (same code, no body) press
//! Ctrl+C, Ctrl+V or Enter in the active window.

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::app::actor::{ActorTx, Msg};
use crate::injection::{self, RemoteKey};

pub const PORT: u16 = 47333;
/// Request line and headers together.
const MAX_HEAD: usize = 8 * 1024;
/// To receive the whole request; transcription time is not counted.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Listens on every interface until the handle is aborted.
pub fn spawn(code: String, max_duration_s: u32, tx: ActorTx) -> JoinHandle<()> {
    // 16 000 samples of 2 bytes per second.
    let max_bytes = max_duration_s as usize * 32_000;
    tokio::spawn(async move {
        // A listener just aborted may not have released the port yet.
        let mut tries = 0;
        let listener = loop {
            match TcpListener::bind(("0.0.0.0", PORT)).await {
                Ok(l) => break l,
                Err(e) if tries < 10 => {
                    tries += 1;
                    tracing::debug!("remote mic: port busy, retrying: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => {
                    tracing::error!(port = PORT, "remote mic: cannot listen: {e}");
                    return;
                }
            }
        };
        tracing::info!(port = PORT, "remote mic listening");
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    tracing::info!(%peer, "remote mic: connection");
                    tokio::spawn(serve(stream, code.clone(), max_bytes, tx.clone()));
                }
                Err(e) => tracing::warn!("remote mic: accept failed: {e}"),
            }
        }
    })
}

async fn serve(stream: TcpStream, code: String, max_bytes: usize, tx: ActorTx) {
    let mut stream = BufReader::new(stream);
    let request =
        tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream, &code, max_bytes)).await;
    let (status, body) = match request {
        Err(_) => (408, String::new()),
        Ok(Err(status)) => (status, String::new()),
        Ok(Ok(Request {
            route: Route::Key(key),
            ..
        })) => match tokio::task::spawn_blocking(move || injection::press(key)).await {
            Ok(Ok(())) => (200, String::new()),
            Ok(Err(e)) => (500, e.to_string()),
            Err(e) => (500, e.to_string()),
        },
        Ok(Ok(req)) => {
            let (reply, rx) = oneshot::channel();
            let samples = pcm_to_f32(&req.body);
            let _ = tx.send(Msg::RemoteDictation { samples, reply });
            match rx.await {
                Ok(Ok(text)) => (200, text),
                Ok(Err(e)) if e == "busy" => (409, e),
                Ok(Err(e)) => (500, e),
                Err(_) => (500, String::new()),
            }
        }
    };
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    let stream = stream.get_mut();
    if let Err(e) = async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.shutdown().await
    }
    .await
    {
        tracing::debug!("remote mic: cannot answer: {e}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Route {
    Dictate,
    Key(RemoteKey),
}

#[derive(Debug, PartialEq)]
struct Head {
    route: Route,
    code: String,
    length: usize,
}

struct Request {
    route: Route,
    body: Vec<u8>,
}

/// Reads the head line by line, checks the code, then reads exactly
/// `Content-Length` bytes: nobody without the code can fill the memory.
async fn read_request(
    stream: &mut BufReader<TcpStream>,
    code: &str,
    max_bytes: usize,
) -> Result<Request, u16> {
    let mut lines = Vec::new();
    let mut limited = stream.take(MAX_HEAD as u64);
    loop {
        let mut line = String::new();
        let n = limited.read_line(&mut line).await.map_err(|_| 400_u16)?;
        // Closed, or the limit is reached.
        if n == 0 || !line.ends_with('\n') {
            return Err(400);
        }
        let line = line.trim_end().to_owned();
        if line.is_empty() {
            break;
        }
        lines.push(line);
    }
    let head = parse_head(&lines, max_bytes)?;
    if !same_code(&head.code, code) {
        tracing::warn!("remote mic: wrong code");
        return Err(403);
    }
    let mut body = vec![0; head.length];
    stream.read_exact(&mut body).await.map_err(|_| 400_u16)?;
    Ok(Request {
        route: head.route,
        body,
    })
}

fn parse_head(lines: &[String], max_bytes: usize) -> Result<Head, u16> {
    let (first, headers) = lines.split_first().ok_or(400_u16)?;
    let mut parts = first.split(' ');
    if parts.next() != Some("POST") {
        return Err(404);
    }
    let route = match parts.next() {
        Some("/dictate") => Route::Dictate,
        Some("/key/copy") => Route::Key(RemoteKey::Copy),
        Some("/key/paste") => Route::Key(RemoteKey::Paste),
        Some("/key/enter") => Route::Key(RemoteKey::Enter),
        _ => return Err(404),
    };
    let mut code = None;
    let mut length = None;
    for h in headers {
        let Some((name, value)) = h.split_once(':') else {
            return Err(400);
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("x-code") {
            code = Some(value.to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().map_err(|_| 400_u16)?);
        }
    }
    let length = match (route, length) {
        (Route::Dictate, None) => return Err(411),
        (_, length) => length.unwrap_or(0),
    };
    if length > max_bytes {
        return Err(413);
    }
    if length % 2 != 0 {
        return Err(400);
    }
    Ok(Head {
        route,
        code: code.unwrap_or_default(),
        length,
    })
}

/// Compares in constant time, so the code cannot be guessed byte by byte.
fn same_code(given: &str, code: &str) -> bool {
    !code.is_empty()
        && given.len() == code.len()
        && given
            .bytes()
            .zip(code.bytes())
            .fold(0, |acc, (a, b)| acc | (a ^ b))
            == 0
}

fn pcm_to_f32(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks()
        .0
        .iter()
        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
        .collect()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Bad Request",
    }
}

/// A new random code: 16 hexadecimal characters (64 bits).
pub fn new_code() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 8];
    getrandom::getrandom(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_a_dictation_request() {
        let head = parse_head(
            &lines(&["POST /dictate HTTP/1.1", "X-Code: abc", "Content-Length: 4"]),
            100,
        );
        assert_eq!(
            head,
            Ok(Head {
                route: Route::Dictate,
                code: "abc".into(),
                length: 4
            })
        );
    }

    #[test]
    fn parses_key_requests_without_body() {
        for (path, key) in [
            ("/key/copy", RemoteKey::Copy),
            ("/key/paste", RemoteKey::Paste),
            ("/key/enter", RemoteKey::Enter),
        ] {
            let head = parse_head(
                &lines(&[&format!("POST {path} HTTP/1.1"), "X-Code: abc"]),
                100,
            );
            assert_eq!(
                head,
                Ok(Head {
                    route: Route::Key(key),
                    code: "abc".into(),
                    length: 0
                })
            );
        }
        assert_eq!(
            parse_head(&lines(&["POST /key/other HTTP/1.1"]), 100),
            Err(404)
        );
    }

    #[test]
    fn refuses_malformed_or_too_long_requests() {
        let max = 100;
        assert_eq!(parse_head(&lines(&["GET / HTTP/1.1"]), max), Err(404));
        assert_eq!(
            parse_head(&lines(&["POST /dictate HTTP/1.1"]), max),
            Err(411)
        );
        assert_eq!(
            parse_head(
                &lines(&["POST /dictate HTTP/1.1", "Content-Length: 102"]),
                max
            ),
            Err(413)
        );
        assert_eq!(
            parse_head(
                &lines(&["POST /dictate HTTP/1.1", "Content-Length: 3"]),
                max
            ),
            Err(400)
        );
        assert_eq!(
            parse_head(&lines(&["POST /dictate HTTP/1.1", "no colon"]), max),
            Err(400)
        );
    }

    #[test]
    fn code_must_match_exactly_and_never_be_empty() {
        assert!(same_code("0123abcd", "0123abcd"));
        assert!(!same_code("0123abce", "0123abcd"));
        assert!(!same_code("0123abc", "0123abcd"));
        assert!(!same_code("", ""));
    }

    /// Sends `request` to a real socket; the fake actor answers a dictation
    /// with its number of samples.
    async fn exchange(request: &[u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve(stream, "secret".into(), 1_000_000, tx).await;
        });
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Msg::RemoteDictation { samples, reply } = msg {
                    let _ = reply.send(Ok(format!("{} samples", samples.len())));
                }
            }
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(request).await.unwrap();
        let mut answer = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut answer))
            .await
            .expect("no answer")
            .unwrap();
        answer
    }

    #[tokio::test]
    async fn dictation_is_answered_with_the_text() {
        let answer = exchange(
            b"POST /dictate HTTP/1.1\r\nX-Code: secret\r\nContent-Length: 4\r\n\r\n\0\0\0\0",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert!(answer.ends_with("\r\n\r\n2 samples"), "{answer}");
    }

    #[tokio::test]
    async fn wrong_code_is_refused_before_the_body() {
        // The announced body is never sent: the answer must not wait for it.
        for code in ["X-Code: other\r\n", ""] {
            let head = format!("POST /dictate HTTP/1.1\r\n{code}Content-Length: 900000\r\n\r\n");
            let answer = exchange(head.as_bytes()).await;
            assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        }
    }

    #[tokio::test]
    async fn endless_header_line_is_cut() {
        let answer = exchange(&[b'a'; MAX_HEAD]).await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
    }

    #[test]
    fn converts_pcm_to_samples() {
        let s = pcm_to_f32(&[0x00, 0x80, 0xff, 0x7f, 0, 0]);
        assert_eq!(s, vec![-1.0, 32767.0 / 32768.0, 0.0]);
    }

    #[test]
    fn new_codes_are_random_hex() {
        let (a, b) = (new_code().unwrap(), new_code().unwrap());
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
