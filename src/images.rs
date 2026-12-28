use crate::store::DraftImage;
use anyhow::Result;
use std::path::{Path, PathBuf};

pub const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_IMAGES: usize = 20;
const DIR: &str = "draft-images";
const OPEN: &str = "{{image:";
const CLOSE: &str = "}}";

#[derive(Debug, Clone, serde::Deserialize)]
pub struct Proposed {
    pub path: String,
    #[serde(default)]
    pub alt: Option<String>,
}

pub struct Checked {
    name: String,
    source: String,
    mime: &'static str,
    alt: String,
    bytes: Vec<u8>,
}

pub fn mime_of(bytes: &[u8]) -> Option<&'static str> {
    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF];
    if bytes.starts_with(PNG) {
        Some("image/png")
    } else if bytes.starts_with(JPEG) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn check(p: &Proposed, n: usize) -> Result<Checked, String> {
    let source = p.path.trim().to_string();
    let path = Path::new(&source);
    if !path.is_absolute() {
        return Err(format!("image {n}: {source:?} is not an absolute path; give the full path (a Windows file is under /mnt/c/...)"));
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("image {n}: {source}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("image {n}: {source} is not a file"));
    }
    let too_big = |size: u64| format!("image {n}: {source} is {size} bytes, over the {MAX_IMAGE_BYTES}-byte cap");
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(too_big(meta.len()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("image {n}: {source}: {e}"))?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(too_big(bytes.len() as u64));
    }
    let mime = mime_of(&bytes).ok_or_else(|| format!("image {n}: {source} is not a PNG, JPEG, GIF or WebP image (judged by its first bytes)"))?;
    let name = path.file_name().and_then(|f| f.to_str()).map(str::to_string).unwrap_or_else(|| format!("image-{n}"));
    let alt = p.alt.as_deref().map(one_line).filter(|a| !a.is_empty()).unwrap_or_else(|| one_line(&name));
    Ok(Checked { name, source, mime, alt, bytes })
}

pub fn check_all(list: &[Proposed]) -> Result<Vec<Checked>, String> {
    if list.len() > MAX_IMAGES {
        return Err(format!("{} images, over the {MAX_IMAGES} one draft takes", list.len()));
    }
    list.iter().enumerate().map(|(i, p)| check(p, i + 1)).collect()
}

pub fn placeholder(n: u32) -> String {
    format!("{OPEN}{n}{CLOSE}")
}

pub fn named(text: &str) -> Vec<u32> {
    let mut out = vec![];
    let mut rest = text;
    while let Some(at) = rest.find(OPEN) {
        let after = &rest[at + OPEN.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 && after[digits..].starts_with(CLOSE) {
            out.push(after[..digits].parse().unwrap_or(u32::MAX));
            rest = &after[digits + CLOSE.len()..];
        } else {
            rest = after;
        }
    }
    out
}

pub fn dangling(texts: &[&str], count: usize) -> Option<u32> {
    texts.iter().flat_map(|t| named(t)).find(|&n| n == 0 || n as usize > count)
}

pub fn dangling_message(n: u32, count: usize) -> String {
    let have = match count {
        0 => "no images".to_string(),
        1 => format!("one image, {}", placeholder(1)),
        c => format!("{c} images, {} to {}", placeholder(1), placeholder(c as u32)),
    };
    format!("the text names {} but the draft has {have}", placeholder(n))
}

pub fn place_unnamed(text: &str, others: &[String], count: usize) -> String {
    let have: Vec<u32> = std::iter::once(text).chain(others.iter().map(String::as_str)).flat_map(named).collect();
    let missing: Vec<String> = (1..=count as u32).filter(|n| !have.contains(n)).map(placeholder).collect();
    if missing.is_empty() {
        return text.to_string();
    }
    let tail = missing.join("\n\n");
    if text.trim().is_empty() {
        tail
    } else {
        format!("{}\n\n{tail}", text.trim_end())
    }
}

fn escaped_alt(alt: &str) -> String {
    alt.replace('\\', "\\\\").replace('[', "\\[").replace(']', "\\]")
}

pub fn markdown(img: &DraftImage, url: &str) -> String {
    format!("![{}]({url})", escaped_alt(&img.alt))
}

pub fn fill(texts: &[&str], images: &[DraftImage], urls: &[String]) -> Vec<String> {
    let mut out: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
    let mut unplaced = vec![];
    for (img, url) in images.iter().zip(urls) {
        let mark = placeholder(img.n);
        let md = markdown(img, url);
        if out.iter().any(|t| t.contains(&mark)) {
            for t in out.iter_mut() {
                *t = t.replace(&mark, &md);
            }
        } else {
            unplaced.push(md);
        }
    }
    if !unplaced.is_empty() {
        if let Some(head) = out.first_mut() {
            let tail = unplaced.join("\n\n");
            *head = if head.trim().is_empty() { tail } else { format!("{}\n\n{tail}", head.trim_end()) };
        }
    }
    out
}

pub fn dir_of(data: &Path, draft_id: &str) -> PathBuf {
    data.join(DIR).join(draft_id)
}

fn safe_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    s.trim_start_matches('.').chars().take(80).collect()
}

pub fn store(data: &Path, draft_id: &str, checked: Vec<Checked>) -> Result<Vec<DraftImage>> {
    let dir = dir_of(data, draft_id);
    let mut out: Vec<DraftImage> = vec![];
    for (i, c) in checked.into_iter().enumerate() {
        let file = dir.join(format!("{}-{}", crate::paths::random_hex(4)?, safe_name(&c.name)));
        if let Err(e) = crate::paths::write_private(&file, &c.bytes) {
            remove_files(&out);
            return Err(e);
        }
        out.push(DraftImage {
            n: i as u32 + 1,
            name: c.name,
            source: c.source,
            path: file.to_string_lossy().into_owned(),
            mime: c.mime.to_string(),
            size: c.bytes.len() as u64,
            alt: c.alt,
            asset_url: None,
        });
    }
    Ok(out)
}

pub fn remove_files(images: &[DraftImage]) {
    for img in images {
        std::fs::remove_file(&img.path).ok();
    }
}

pub fn remove_dir(data: &Path, draft_id: &str) {
    std::fs::remove_dir_all(dir_of(data, draft_id)).ok();
}

#[cfg(test)]
pub mod testing {
    pub const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
    pub const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 16, b'J', b'F', b'I', b'F'];

    pub fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("desk-img-{tag}-{}", crate::paths::random_hex(4).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    fn img(n: u32, alt: &str) -> DraftImage {
        DraftImage { n, name: format!("{n}.png"), source: String::new(), path: String::new(), mime: "image/png".into(), size: 1, alt: alt.into(), asset_url: None }
    }

    #[test]
    fn the_four_formats_are_known_by_their_first_bytes_and_anything_else_is_not() {
        assert_eq!(mime_of(PNG), Some("image/png"));
        assert_eq!(mime_of(JPEG), Some("image/jpeg"));
        assert_eq!(mime_of(b"GIF89a...."), Some("image/gif"));
        assert_eq!(mime_of(b"RIFF\x10\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(mime_of(b"RIFF\x10\0\0\0WAVEfmt "), None);
        assert_eq!(mime_of(b"%PDF-1.7"), None);
        assert_eq!(mime_of(b"<svg xmlns"), None);
        assert_eq!(mime_of(&PNG[..4]), None);
    }

    #[test]
    fn a_proposed_image_is_refused_unless_it_is_an_absolute_existing_small_image_file() {
        let dir = scratch("check");
        let png = dir.join("scope 1.png");
        std::fs::write(&png, PNG).unwrap();
        let pdf = dir.join("notes.png");
        std::fs::write(&pdf, b"%PDF-1.7 not an image").unwrap();
        let big = dir.join("big.png");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_IMAGE_BYTES + 1).unwrap();
        let p = |path: &std::path::Path| Proposed { path: path.to_string_lossy().into_owned(), alt: None };
        let refused = |list: Vec<Proposed>| check_all(&list).err().expect("accepted");
        assert!(refused(vec![Proposed { path: "shots/a.png".into(), alt: None }]).contains("not an absolute path"));
        assert!(refused(vec![p(&dir.join("gone.png"))]).contains("gone.png"));
        assert!(refused(vec![p(&dir)]).contains("not a file"));
        let m = refused(vec![p(&png), p(&pdf)]);
        assert!(m.starts_with("image 2:") && m.contains("not a PNG, JPEG, GIF or WebP"), "{m}");
        let m = refused(vec![p(&big)]);
        assert!(m.contains(&format!("{} bytes", MAX_IMAGE_BYTES + 1)) && m.contains("cap"), "{m}");
        assert!(refused((0..=MAX_IMAGES).map(|_| p(&png)).collect()).contains("over the 20"));
        let ok = check_all(&[p(&png), Proposed { path: png.to_string_lossy().into_owned(), alt: Some(" rising\n edge ".into()) }]).ok().unwrap();
        assert_eq!((ok[0].mime, ok[0].alt.as_str(), ok[0].name.as_str()), ("image/png", "scope 1.png", "scope 1.png"));
        assert_eq!(ok[1].alt, "rising edge");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn placeholders_are_read_exactly_and_one_past_the_images_dangles() {
        assert_eq!(named("a {{image:1}} b {{image:12}}{{image:}} {{image:x}} {{ image:3 }} {{image:2}"), vec![1, 12]);
        assert_eq!(named("{{image:99999999999}}"), vec![u32::MAX]);
        assert_eq!(dangling(&["{{image:1}}", "{{image:2}}"], 2), None);
        assert_eq!(dangling(&["{{image:1}}", "{{image:3}}"], 2), Some(3));
        assert_eq!(dangling(&["{{image:0}}"], 2), Some(0));
        assert_eq!(dangling_message(3, 2), "the text names {{image:3}} but the draft has 2 images, {{image:1}} to {{image:2}}");
        assert_eq!(dangling_message(1, 0), "the text names {{image:1}} but the draft has no images");
    }

    #[test]
    fn an_image_no_text_names_gets_its_placeholder_at_the_end() {
        assert_eq!(place_unnamed("Look:\n{{image:2}}\n", &[], 3), "Look:\n{{image:2}}\n\n{{image:1}}\n\n{{image:3}}");
        assert_eq!(place_unnamed("head", &["{{image:1}}".to_string()], 2), "head\n\n{{image:2}}");
        assert_eq!(place_unnamed("  ", &[], 1), "{{image:1}}");
        assert_eq!(place_unnamed("all {{image:1}}", &[], 1), "all {{image:1}}");
    }

    #[test]
    fn each_placeholder_becomes_its_markdown_and_an_unnamed_image_goes_after_the_first_text() {
        let images = [img(1, "first [scope]"), img(2, "second"), img(10, "tenth")];
        let urls = ["https://u/1".to_string(), "https://u/2".to_string(), "https://u/10".to_string()];
        let out = fill(&["A {{image:10}} B {{image:1}}", "reply {{image:1}}"], &images, &urls);
        assert_eq!(out[0], "A ![tenth](https://u/10) B ![first \\[scope\\]](https://u/1)\n\n![second](https://u/2)");
        assert_eq!(out[1], "reply ![first \\[scope\\]](https://u/1)");
        assert_eq!(fill(&[""], &images[1..2], &urls[1..2]), vec!["![second](https://u/2)"]);
    }

    #[test]
    fn stored_copies_are_owner_only_named_safely_and_removed_with_the_draft() {
        let dir = scratch("store");
        let src = dir.join("a.png");
        std::fs::write(&src, PNG).unwrap();
        let checked = check_all(&[Proposed { path: src.to_string_lossy().into_owned(), alt: None }, Proposed { path: src.to_string_lossy().into_owned(), alt: None }]).ok().unwrap();
        let data = dir.join("data");
        let stored = store(&data, "d7", checked).unwrap();
        assert_eq!(stored.iter().map(|i| i.n).collect::<Vec<_>>(), vec![1, 2]);
        assert_ne!(stored[0].path, stored[1].path);
        for s in &stored {
            assert!(s.path.starts_with(&*dir_of(&data, "d7").to_string_lossy()) && s.path.ends_with("-a.png"), "{}", s.path);
            assert_eq!(std::fs::read(&s.path).unwrap(), PNG);
            assert_eq!((s.size, s.mime.as_str(), s.source.as_str()), (PNG.len() as u64, "image/png", &*src.to_string_lossy()));
        }
        assert_eq!(safe_name("../x y?.png"), "_x_y_.png");
        remove_dir(&data, "d7");
        assert!(!dir_of(&data, "d7").exists());
        std::fs::remove_dir_all(dir).ok();
    }
}
