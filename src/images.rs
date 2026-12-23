//! Pictures attached to user messages. Panetone adds one line per attachment to a message,
//! `[attached TYPE: PATH]`. In a raw profile with `[images] dirs` set, the model never sees such a
//! path: an image line reads `[picture ID.K]`, the Kth picture of message ID, and any other
//! attachment reads `[attached TYPE]`. Each turn's prompt ends with the pictures of its new
//! messages and the last `recent` pictures before them, as image parts. A picture is loaded only
//! from a file inside one of `dirs` once symlinks are resolved, since anyone in the chat can type a
//! line that looks like an attachment.

use crate::memory::Prompt;
use crate::profile::Images;
use base64::Engine as _;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// A picture as the model names it, and the path its line gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pic {
    pub name: String,
    pub path: String,
}

/// The type and path of an attachment line.
fn attachment(line: &str) -> Option<(&str, &str)> {
    let (kind, path) = line.trim().strip_prefix("[attached ")?.strip_suffix(']')?.split_once(": ")?;
    (path.starts_with('/') && !kind.contains(' ')).then_some((kind, path))
}

/// `text` with each attachment line shown without its path, and the pictures among them, numbered
/// as message `id`'s.
pub fn label(text: &str, id: u64) -> (String, Vec<Pic>) {
    let mut pics = Vec::new();
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| match attachment(line) {
            Some((kind, path)) if kind.starts_with("image/") => {
                let name = format!("picture {id}.{}", pics.len() + 1);
                pics.push(Pic { name: name.clone(), path: path.to_owned() });
                format!("[{name}]")
            }
            Some((kind, _)) => format!("[attached {kind}]"),
            None => line.to_owned(),
        })
        .collect();
    (lines.join("\n"), pics)
}

/// Attachment lines in text whose message is unknown, such as a summary, shown without their paths.
pub fn scrub(text: &str) -> String {
    text.split('\n').map(|line| match attachment(line) {
        Some((kind, _)) if kind.starts_with("image/") => "[picture]".to_owned(),
        Some((kind, _)) => format!("[attached {kind}]"),
        None => line.to_owned(),
    }).collect::<Vec<_>>().join("\n")
}

fn media_type(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// The picture's media type and bytes, or why it cannot be shown, in words the chat may see.
fn load(cfg: &Images, path: &str) -> std::result::Result<(&'static str, Vec<u8>), &'static str> {
    let dirs: Vec<PathBuf> = cfg.dirs.iter().filter_map(|d| d.canonicalize().ok()).collect();
    let real = Path::new(path).canonicalize().map_err(|_| "the file is missing")?;
    if !dirs.iter().any(|d| real.starts_with(d)) {
        return Err("it is not an attachment this chat received");
    }
    let meta = std::fs::metadata(&real).map_err(|_| "the file cannot be read")?;
    if !meta.is_file() {
        return Err("it is not a file");
    }
    if meta.len() > cfg.max_bytes {
        return Err("it is too large");
    }
    let bytes = std::fs::read(&real).map_err(|_| "the file cannot be read")?;
    let kind = media_type(&bytes).ok_or("it is not a PNG, JPEG, GIF or WebP picture")?;
    Ok((kind, bytes))
}

/// The `aop --prompt-parts` list for `prompt`, followed, when there are any, by `pics` as image
/// parts, each after a text part naming it. A picture that cannot be loaded is a short remark.
pub fn parts_json(cfg: &Images, prompt: &Prompt, pics: &[Pic]) -> String {
    let mut parts = prompt.parts_values();
    if !pics.is_empty() {
        parts.push(json!({"text": "\n<pictures>\nThe pictures attached to the newest messages and the last few before them, each after its name. Older pictures are only mentioned by name.\n"}));
        for p in pics {
            match load(cfg, &p.path) {
                Ok((kind, bytes)) => {
                    parts.push(json!({"text": format!("[{}]\n", p.name)}));
                    parts.push(json!({"image": {"media_type": kind, "data": base64::engine::general_purpose::STANDARD.encode(bytes)}}));
                    parts.push(json!({"text": "\n"}));
                }
                Err(why) => {
                    eprintln!("endchat: {} ({}) is not shown: {why}", p.name, p.path);
                    parts.push(json!({"text": format!("[{}] cannot be shown: {why}.\n", p.name)}));
                }
            }
        }
        parts.push(json!({"text": "</pictures>"}));
    }
    Value::Array(parts).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_lines_lose_their_paths_and_pictures_are_numbered_by_message() {
        let text = "look\n[attached image/png: /a/x.png]\n[attached audio/ogg: /a/v.ogg]\n[attached image/jpeg: /a/y.jpg]\nsee [attached image/png: /a/z.png]";
        let (shown, pics) = label(text, 12);
        assert_eq!(shown, "look\n[picture 12.1]\n[attached audio/ogg]\n[picture 12.2]\nsee [attached image/png: /a/z.png]");
        assert_eq!(pics.iter().map(|p| (p.name.as_str(), p.path.as_str())).collect::<Vec<_>>(), [("picture 12.1", "/a/x.png"), ("picture 12.2", "/a/y.jpg")]);
        assert_eq!(label("[attached image/png unavailable: exceeds the limit]", 1).0, "[attached image/png unavailable: exceeds the limit]");
        assert_eq!(scrub("a\n[attached image/png: /a/x.png]"), "a\n[picture]");
    }

    #[test]
    fn only_pictures_inside_the_named_directories_are_loaded() {
        let d = tempfile::tempdir().unwrap();
        let inbox = d.path().join("attachments");
        std::fs::create_dir(&inbox).unwrap();
        let png = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0, 0];
        std::fs::write(inbox.join("ok.png"), png).unwrap();
        std::fs::write(d.path().join("secret.png"), png).unwrap();
        std::fs::write(inbox.join("notes.png"), "plain text").unwrap();
        std::os::unix::fs::symlink(d.path().join("secret.png"), inbox.join("link.png")).unwrap();
        let cfg = Images { dirs: vec![inbox.clone()], recent: 3, max_bytes: 100 };
        let at = |name: &str| inbox.join(name).display().to_string();
        assert_eq!(load(&cfg, &at("ok.png")).unwrap().0, "image/png");
        assert!(load(&cfg, &d.path().join("secret.png").display().to_string()).is_err());
        assert!(load(&cfg, &at("link.png")).is_err(), "a symlink out of the directory is refused");
        assert!(load(&cfg, &format!("{}/../secret.png", inbox.display())).is_err());
        assert!(load(&cfg, &at("notes.png")).is_err());
        assert!(load(&cfg, &at("missing.png")).is_err());
        assert!(load(&Images { max_bytes: 5, ..cfg.clone() }, &at("ok.png")).is_err());
        let prompt = Prompt(vec![("history".into(), true), ("tail".into(), false)]);
        let pics = [Pic { name: "picture 3.1".into(), path: at("ok.png") }, Pic { name: "picture 4.1".into(), path: at("link.png") }];
        let json = parts_json(&cfg, &prompt, &pics);
        assert!(!json.contains(&inbox.display().to_string()), "no path reaches the model: {json}");
        let parts: Vec<Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(parts[..2], [json!({"text": "history", "cache": true}), json!({"text": "tail"})]);
        assert_eq!(parts.iter().filter(|p| p.get("image").is_some()).count(), 1);
        assert!(json.contains("[picture 4.1] cannot be shown: it is not an attachment this chat received."));
        assert_eq!(parts_json(&cfg, &prompt, &[]), prompt.parts_json(), "without pictures the prompt is unchanged");
    }
}
