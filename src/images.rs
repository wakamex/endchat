//! Pictures attached to user messages. Panetone adds one line per attachment to a message,
//! `[attached TYPE: PATH]`. In a raw profile with `[images] dirs` set, the model never sees such a
//! path: an image line reads `[picture ID.K]`, the Kth picture of message ID, and any other
//! attachment reads `[attached TYPE]`. Each turn's prompt ends with the pictures of its new
//! messages and the last `recent` pictures before them, as image parts. A picture is loaded only
//! from a file inside one of `dirs` once symlinks are resolved, since anyone in the chat can type a
//! line that looks like an attachment.

use crate::memory::Prompt;
use crate::profile::Images;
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

fn extension(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("webp"),
        _ => None,
    }
}

/// The longest side, in pixels, Claude takes in a request with `images` pictures.
fn edge_limit(images: usize) -> usize {
    if images > 20 { 2000 } else { 8000 }
}

/// The picture's bytes and file extension, or why it cannot be shown, in words the chat may see.
/// The checks run on the bytes read, which are the bytes sent.
fn load(cfg: &Images, path: &str, edge: usize) -> std::result::Result<(Vec<u8>, &'static str), &'static str> {
    let dirs: Vec<PathBuf> = cfg.dirs.iter().filter_map(|d| d.canonicalize().ok()).collect();
    let real = Path::new(path).canonicalize().map_err(|_| "the file is missing")?;
    if !dirs.iter().any(|d| real.starts_with(d)) {
        return Err("it is not an attachment this chat received");
    }
    let file = std::fs::File::open(&real).map_err(|_| "the file cannot be read")?;
    let meta = file.metadata().map_err(|_| "the file cannot be read")?;
    if !meta.is_file() {
        return Err("it is not a file");
    }
    if meta.len() > cfg.max_bytes {
        return Err("it is too large");
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(file, cfg.max_bytes + 1), &mut bytes).map_err(|_| "the file cannot be read")?;
    if bytes.len() as u64 > cfg.max_bytes {
        return Err("it is too large");
    }
    let ext = extension(&bytes).ok_or("it is not a PNG, JPEG, GIF or WebP picture")?;
    let size = imagesize::blob_size(&bytes).map_err(|_| "the picture is damaged")?;
    if size.width.max(size.height) > edge {
        return Err("it is too large");
    }
    Ok((bytes, ext))
}

/// A prompt as `aop --prompt-parts` takes it, with its pictures.
pub struct Built {
    /// The parts list.
    pub json: String,
    /// The text parts joined, which AOP records as the run's prompt.
    pub text: String,
    /// The private copies the image parts name, to be removed once the turn's runs are done.
    pub files: Vec<PathBuf>,
}

/// `prompt` followed, when there are any, by `pics`, each after a text part naming it. A picture
/// that cannot be loaded is a short remark. Each one shown is a private copy, written to `scratch`,
/// of the bytes that were checked, so the file AOP reads is the file endchat checked.
/// What a turn's pictures section says before its pictures.
pub const TURN_INTRO: &str = "The pictures attached to the newest messages and the last few before them, each after its name. Older pictures are only mentioned by name.";
/// What the pictures section of tool results says before its pictures.
pub const RESULT_INTRO: &str = "The pictures in the results above, each after its name.";

pub fn build(cfg: &Images, scratch: &Path, prompt: &Prompt, pics: &[Pic], intro: &str) -> Built {
    let mut parts = prompt.parts_values();
    let mut text = prompt.text();
    let mut files = Vec::new();
    let mut say = |parts: &mut Vec<Value>, t: String| {
        text.push_str(&t);
        parts.push(json!({"text": t}));
    };
    if !pics.is_empty() {
        say(&mut parts, format!("\n<pictures>\n{intro}\n"));
        for p in pics {
            let copied = load(cfg, &p.path, edge_limit(pics.len())).and_then(|(bytes, ext)| {
                let copy = scratch.join(format!("picture-{}-{}.{ext}", std::process::id(), crate::util::now_iso().replace([':', '-'], "") + &format!("-{}", files.len())));
                write_private(&copy, &bytes).map(|()| copy).map_err(|_| "it could not be prepared")
            });
            match copied {
                Ok(copy) => {
                    say(&mut parts, format!("[{}]\n", p.name));
                    parts.push(json!({"image": copy.display().to_string()}));
                    files.push(copy);
                    say(&mut parts, "\n".into());
                }
                Err(why) => {
                    eprintln!("endchat: {} ({}) is not shown: {why}", p.name, p.path);
                    say(&mut parts, format!("[{}] cannot be shown: {why}.\n", p.name));
                }
            }
        }
        say(&mut parts, "</pictures>".into());
    }
    Built { json: Value::Array(parts).to_string(), text, files }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?.write_all(bytes)
}

#[cfg(test)]
pub mod tests {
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

    /// A real 1x1 PNG.
    pub const PNG: [u8; 67] = [
        0x89, 0x50, 0x4e, 0x47, 0xd, 0xa, 0x1a, 0xa, 0x0, 0x0, 0x0, 0xd, 0x49, 0x48, 0x44, 0x52, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x1, 0x8, 0x0, 0x0, 0x0, 0x0, 0x3a, 0x7e, 0x9b, 0x55, 0x0, 0x0, 0x0, 0xa,
        0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0x0, 0x0, 0x0, 0x2, 0x0, 0x1, 0x48, 0xaf, 0xa4, 0x71, 0x0, 0x0, 0x0, 0x0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn only_pictures_inside_the_named_directories_are_loaded_and_aop_gets_a_private_copy() {
        let d = tempfile::tempdir().unwrap();
        let inbox = d.path().join("attachments");
        let scratch = d.path().join("scratch");
        std::fs::create_dir(&inbox).unwrap();
        std::fs::create_dir(&scratch).unwrap();
        std::fs::write(inbox.join("ok.png"), PNG).unwrap();
        std::fs::write(d.path().join("secret.png"), PNG).unwrap();
        std::fs::write(inbox.join("notes.png"), "plain text").unwrap();
        std::fs::write(inbox.join("cut.png"), &PNG[..20]).unwrap();
        std::os::unix::fs::symlink(d.path().join("secret.png"), inbox.join("link.png")).unwrap();
        let cfg = Images { dirs: vec![inbox.clone()], recent: 3, max_bytes: 100 };
        let at = |name: &str| inbox.join(name).display().to_string();
        assert_eq!(load(&cfg, &at("ok.png"), 8000).unwrap(), (PNG.to_vec(), "png"));
        assert!(load(&cfg, &d.path().join("secret.png").display().to_string(), 8000).is_err());
        assert!(load(&cfg, &at("link.png"), 8000).is_err(), "a symlink out of the directory is refused");
        assert!(load(&cfg, &format!("{}/../secret.png", inbox.display()), 8000).is_err());
        assert!(load(&cfg, &at("notes.png"), 8000).is_err());
        assert!(load(&cfg, &at("cut.png"), 8000).is_err());
        assert!(load(&cfg, &at("missing.png"), 8000).is_err());
        assert!(load(&cfg, &inbox.display().to_string(), 8000).is_err(), "a directory is not a picture");
        assert!(load(&Images { max_bytes: 5, ..cfg.clone() }, &at("ok.png"), 8000).is_err());
        let prompt = Prompt(vec![("history".into(), true), ("tail".into(), false)]);
        let pics = [Pic { name: "picture 3.1".into(), path: at("ok.png") }, Pic { name: "picture 4.1".into(), path: at("link.png") }];
        let built = build(&cfg, &scratch, &prompt, &pics, TURN_INTRO);
        assert!(!built.json.contains(&inbox.display().to_string()), "no attachment path reaches AOP or the model: {}", built.json);
        let parts: Vec<Value> = serde_json::from_str(&built.json).unwrap();
        assert_eq!(parts[..2], [json!({"text": "history", "cache": true}), json!({"text": "tail"})]);
        let images: Vec<&str> = parts.iter().filter_map(|p| p.get("image")?.as_str()).collect();
        assert_eq!(images.len(), 1);
        assert_eq!(built.files, [PathBuf::from(images[0])]);
        assert!(images[0].starts_with(&scratch.display().to_string()));
        assert_eq!(std::fs::read(images[0]).unwrap(), PNG, "the copy holds the checked bytes");
        assert_eq!(built.text, parts.iter().filter_map(|p| p.get("text")?.as_str()).collect::<String>(), "the text is what AOP records as the prompt");
        assert!(built.text.contains("[picture 4.1] cannot be shown: it is not an attachment this chat received."));
        let none = build(&cfg, &scratch, &prompt, &[], TURN_INTRO);
        assert_eq!((none.json, none.text), (prompt.parts_json(), prompt.text()), "without pictures the prompt is unchanged");
    }
}
