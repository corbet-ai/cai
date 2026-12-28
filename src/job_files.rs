//! The part of `cai job` that deals with files: the working folder of each
//! attempt, the wishes of `want`, and the look at what the harness left in
//! `files/`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use caih::error::{ErrorInfo, ErrorKind};
use caiu::RunRecord;
use rustix::fs::{Dir, Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::job::{create_dir_0700, sha256_hex};

/// The media types that can be told from a file's first bytes.
const KNOWN_TYPES: [&str; 9] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "audio/mpeg",
    "audio/wav",
    "audio/flac",
    "audio/ogg",
    "video/mp4",
    "video/webm",
];

/// `want` of a request, already checked against its schema.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Want {
    media_types: Vec<String>,
    count: u64,
    aspect: Option<String>,
    min_width: Option<u64>,
    width: Option<u64>,
    height: Option<u64>,
    seconds: Option<f64>,
    tempo: Option<f64>,
    sound: Option<bool>,
    language: Option<String>,
    voice: Option<String>,
}

impl Want {
    /// False when no file could ever be accepted, so nothing should be spent on it.
    pub(crate) fn can_be_checked(&self) -> bool {
        self.media_types
            .iter()
            .any(|t| KNOWN_TYPES.contains(&t.as_str()))
    }

    /// The section added at the end of the brief.
    pub(crate) fn brief_section(&self, seed: Option<u64>) -> String {
        let mut lines = vec![
            format!("number of files: {}", self.count),
            format!("media type: {}", self.media_types.join(" or ")),
        ];
        let mut add = |line: Option<String>| lines.extend(line);
        add(self
            .aspect
            .as_ref()
            .map(|a| format!("shape (width:height): {a}")));
        add(self
            .min_width
            .map(|n| format!("width: at least {n} pixels")));
        add(self.width.map(|n| format!("width: exactly {n} pixels")));
        add(self.height.map(|n| format!("height: exactly {n} pixels")));
        add(self.seconds.map(|n| format!("length: {n} seconds")));
        add(self.tempo.map(|n| format!("tempo: {n} beats per minute")));
        add(self.sound.map(|s| {
            let s = if s { "with sound of its own" } else { "silent" };
            format!("sound: {s}")
        }));
        add(self.language.as_ref().map(|l| format!("language: {l}")));
        add(self.voice.as_ref().map(|v| format!("voice: {v}")));
        add(seed.map(|n| format!("seed: {n}")));
        let mut out = String::from("\n\nFiles to hand back:\n");
        for line in lines {
            out.push_str(&format!("- {line}\n"));
        }
        out.push_str(
            "Put the finished files into the folder `files/` of the working directory. \
             Put nothing else there.\n",
        );
        out
    }

    /// What is wrong with a file, as far as it can be measured.
    fn miss(&self, m: &Measured) -> Option<&'static str> {
        if !self.media_types.iter().any(|t| t == m.media_type) {
            return Some("a file has a media type that was not asked for");
        }
        if m.media_type.starts_with("image/") && m.size.is_none() {
            return Some("the size of a picture cannot be read from its header");
        }
        if let Some((w, h)) = m.size {
            let (w, h) = (u64::from(w), u64::from(h));
            let ratio = self.aspect.as_deref().and_then(|a| {
                let (x, y) = a.split_once(':')?;
                Some(x.parse::<f64>().ok()? / y.parse::<f64>().ok()?)
            });
            if ratio.is_some_and(|r| (w as f64 / h as f64 - r).abs() > r * 0.01) {
                return Some("a picture has another shape than asked for");
            }
            if self.min_width.is_some_and(|n| w < n) {
                return Some("a picture is narrower than asked for");
            }
            if self.width.is_some_and(|n| w != n) || self.height.is_some_and(|n| h != n) {
                return Some("a picture does not have the exact size asked for");
            }
        }
        if let (Some(want), Some(got)) = (self.seconds, m.seconds)
            && (got - want).abs() > want * 0.05
        {
            return Some("a file has another length than asked for");
        }
        None
    }
}

/// What a file's own bytes say.
#[derive(Debug, PartialEq)]
struct Measured {
    media_type: &'static str,
    size: Option<(u32, u32)>,
    seconds: Option<f64>,
}

fn take<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}

fn be16(b: &[u8], at: usize) -> Option<u32> {
    Some(u16::from_be_bytes(take(b, at)?).into())
}

fn le16(b: &[u8], at: usize) -> Option<u32> {
    Some(u16::from_le_bytes(take(b, at)?).into())
}

fn le24(b: &[u8], at: usize) -> Option<u32> {
    let [x, y, z] = take(b, at)?;
    Some(u32::from_le_bytes([x, y, z, 0]))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(take(b, at)?))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(take(b, at)?))
}

fn media_type(b: &[u8]) -> Option<&'static str> {
    let at = |i: usize, s: &[u8]| b.get(i..i + s.len()) == Some(s);
    if at(0, b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if at(0, b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        Some("image/webp")
    } else if at(0, b"RIFF") && at(8, b"WAVE") {
        Some("audio/wav")
    } else if at(0, b"fLaC") {
        Some("audio/flac")
    } else if at(0, b"OggS") {
        Some("audio/ogg")
    } else if at(4, b"ftyp") {
        // The same box starts still pictures and sound-only files: only film brands count.
        let film: [&[u8]; 9] = [
            b"isom", b"iso2", b"iso4", b"iso5", b"iso6", b"mp41", b"mp42", b"avc1", b"M4V ",
        ];
        film.iter().any(|brand| at(8, brand)).then_some("video/mp4")
    } else if at(0, b"\x1a\x45\xdf\xa3") {
        // The same header starts Matroska; the document type tells them apart.
        let head = &b[..b.len().min(64)];
        head.windows(4)
            .any(|w| w == b"webm")
            .then_some("video/webm")
    } else if at(0, b"ID3") || is_mp3_frame(b) {
        Some("audio/mpeg")
    } else {
        None
    }
}

/// An MPEG audio layer III frame header.
fn is_mp3_frame(b: &[u8]) -> bool {
    let Some([a, v, r]) = take(b, 0) else {
        return false;
    };
    a == 0xff
        && v & 0xe0 == 0xe0
        && (v >> 3) & 3 != 1
        && (v >> 1) & 3 == 1
        && r >> 4 != 0xf
        && (r >> 2) & 3 != 3
}

fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    let mut at = 2;
    loop {
        if *b.get(at)? != 0xff {
            return None;
        }
        match *b.get(at + 1)? {
            // Fill byte, then markers without a length.
            0xff => at += 1,
            0x01 | 0xd0..=0xd8 => at += 2,
            // Picture data or the end before any frame header.
            0xd9 | 0xda => return None,
            // Frame headers; C4, C8 and CC are tables, not frames.
            m @ 0xc0..=0xcf if !matches!(m, 0xc4 | 0xc8 | 0xcc) => {
                return Some((be16(b, at + 7)?, be16(b, at + 5)?));
            }
            _ => at += 2 + be16(b, at + 2)? as usize,
        }
    }
}

fn webp_size(b: &[u8]) -> Option<(u32, u32)> {
    match &take::<4>(b, 12)? {
        b"VP8 " if take(b, 23)? == [0x9d, 0x01, 0x2a] => {
            Some((le16(b, 26)? & 0x3fff, le16(b, 28)? & 0x3fff))
        }
        b"VP8L" if *b.get(20)? == 0x2f => {
            let bits = le32(b, 21)?;
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => Some((le24(b, 24)? + 1, le24(b, 27)? + 1)),
        _ => None,
    }
}

fn wav_seconds(b: &[u8]) -> Option<f64> {
    let (mut at, mut rate) = (12usize, None);
    loop {
        let id: [u8; 4] = take(b, at)?;
        let len = le32(b, at + 4)? as usize;
        let body = at + 8;
        match &id {
            b"fmt " => rate = le32(b, body + 8).filter(|&r| r > 0),
            // A cut-off file holds less than its header says.
            b"data" => return Some(len.min(b.len() - body) as f64 / f64::from(rate?)),
            _ => {}
        }
        at = body.checked_add(len)?.checked_add(len & 1)?;
    }
}

fn flac_seconds(b: &[u8]) -> Option<f64> {
    // The first block must be STREAMINFO.
    if b.get(4)? & 0x7f != 0 {
        return None;
    }
    let packed = u64::from_be_bytes(take(b, 18)?);
    let rate = packed >> 44;
    let samples = packed & 0xf_ffff_ffff;
    // Zero samples means "not known".
    (rate > 0 && samples > 0).then_some(samples as f64 / rate as f64)
}

fn measure(b: &[u8]) -> Option<Measured> {
    let media_type = media_type(b)?;
    let size = match media_type {
        "image/png" if take::<4>(b, 12) == Some(*b"IHDR") => be32(b, 16).zip(be32(b, 20)),
        "image/jpeg" => jpeg_size(b),
        "image/webp" => webp_size(b),
        _ => None,
    }
    .filter(|&(w, h)| w > 0 && h > 0);
    let seconds = match media_type {
        "audio/wav" => wav_seconds(b),
        "audio/flac" => flac_seconds(b),
        _ => None,
    };
    Some(Measured {
        media_type,
        size,
        seconds,
    })
}

/// A name from the harness, reduced to plain characters and unused so far.
fn safe_name(raw: &[u8], taken: &BTreeSet<String>) -> String {
    let plain: String = String::from_utf8_lossy(raw)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let plain = plain.trim_start_matches(['.', '-']);
    let (stem, ext) = match plain.rsplit_once('.') {
        Some((s, e)) if e.len() <= 8 => (s, format!(".{e}")),
        _ => (plain, String::new()),
    };
    // All ASCII by now, so any length is a character boundary.
    let stem = &stem[..stem.len().min(100)];
    let stem = if stem.is_empty() { "file" } else { stem };
    let mut name = format!("{stem}{ext}");
    let mut n = 1;
    while taken.contains(&name) {
        n += 1;
        name = format!("{stem}-{n}{ext}");
    }
    name
}

struct Found {
    name: String,
    bytes: Vec<u8>,
    measured: Measured,
}

/// Read what lies in `work/files`. The error is why the attempt missed; it never
/// repeats anything the harness wrote.
fn collect(work: &Path, want: &Want) -> std::result::Result<Vec<Found>, &'static str> {
    const GONE: &str = "the folder files/ is missing, a link, or cannot be read";
    let folder = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let work = open(work, folder, Mode::empty()).map_err(|_| GONE)?;
    let dir = openat(&work, "files", folder, Mode::empty()).map_err(|_| GONE)?;
    let mut names = Vec::new();
    for entry in Dir::read_from(&dir).map_err(|_| GONE)? {
        let name = entry.map_err(|_| GONE)?.file_name().to_bytes().to_vec();
        if name != b"." && name != b".." {
            names.push(name);
        }
    }
    if names.len() as u64 != want.count {
        return Err("files/ does not hold the number of files asked for");
    }
    names.sort();
    let mut taken = BTreeSet::new();
    let mut found = Vec::new();
    for raw in names {
        const ODD: &str = "files/ holds something that is not a plain file of its own";
        // NONBLOCK: a pipe under that name must not hold us up.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let name = OsString::from_vec(raw.clone());
        let fd = openat(&dir, &name, flags, Mode::empty()).map_err(|_| ODD)?;
        let mut file = std::fs::File::from(fd);
        let meta = file.metadata().map_err(|_| ODD)?;
        // A second name means the file may be one from elsewhere.
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(ODD);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|_| ODD)?;
        let measured = measure(&bytes).ok_or("a file has no media type that is recognised")?;
        if let Some(why) = want.miss(&measured) {
            return Err(why);
        }
        let name = safe_name(&raw, &taken);
        taken.insert(name.clone());
        found.push(Found {
            name,
            bytes,
            measured,
        });
    }
    Ok(found)
}

/// Validate raw bytes returned by the approval service against `want` using the
/// same header inspection and wish checks as harness files.
pub(crate) fn accept_bytes(
    bytes: Vec<u8>,
    want: &Want,
) -> std::result::Result<Accepted, &'static str> {
    if want.count != 1 {
        return Err("only a single output file can be accepted from one paid call");
    }
    let measured = measure(&bytes).ok_or("a file has no media type that is recognised")?;
    if let Some(why) = want.miss(&measured) {
        return Err(why);
    }
    let ext = match measured.media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/flac" => "flac",
        "audio/ogg" => "ogg",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        _ => "bin",
    };
    Ok(Accepted(vec![Found {
        name: format!("output.{ext}"),
        bytes,
        measured,
    }]))
}

/// The accepted files of the attempt that passed.
pub(crate) struct Accepted(Vec<Found>);

impl Accepted {
    /// Wishes from `want` that could not be checked on the accepted files.
    pub(crate) fn unchecked(&self, want: &Want) -> Vec<&'static str> {
        let no_size = self.0.iter().any(|f| f.measured.size.is_none());
        let no_seconds = self.0.iter().any(|f| f.measured.seconds.is_none());
        let mut out = Vec::new();
        if want.aspect.is_some() && no_size {
            out.push("aspect");
        }
        if want.min_width.is_some() && no_size {
            out.push("min_width");
        }
        if want.width.is_some() && no_size {
            out.push("width");
        }
        if want.height.is_some() && no_size {
            out.push("height");
        }
        if want.seconds.is_some() && no_seconds {
            out.push("seconds");
        }
        if want.tempo.is_some() {
            out.push("tempo");
        }
        if want.sound.is_some() {
            out.push("sound");
        }
        if want.language.is_some() {
            out.push("language");
        }
        if want.voice.is_some() {
            out.push("voice");
        }
        out
    }

    /// Copy into `out/files` and describe them for the result. The bytes are those
    /// that were checked, whatever happens to the working folder meanwhile.
    pub(crate) fn store(&self, out: &Path) -> Result<Vec<Value>> {
        let dir = out.join("files");
        create_dir_0700(&dir)?;
        let mut outputs = Vec::new();
        for f in &self.0 {
            let path = dir.join(&f.name);
            std::fs::File::create_new(&path)
                .and_then(|mut file| file.write_all(&f.bytes))
                .with_context(|| format!("cannot write {}", path.display()))?;
            let mut o = json!({
                "path": format!("files/{}", f.name),
                "sha256": sha256_hex(&f.bytes),
                "media_type": f.measured.media_type,
                "size": f.bytes.len(),
            });
            if let Some((w, h)) = f.measured.size {
                o["width"] = json!(w);
                o["height"] = json!(h);
            }
            if let Some(s) = f.measured.seconds.filter(|&s| s > 0.0) {
                o["seconds"] = json!(s);
            }
            outputs.push(o);
        }
        Ok(outputs)
    }
}

/// The working folders of a job: `work`, then `work2`, `work3`, ... so that no
/// attempt sees what an earlier one left or changed.
pub(crate) struct Folders {
    pub(crate) out: PathBuf,
    /// `(path below the input folder, bytes)`.
    pub(crate) inputs: Vec<(String, Vec<u8>)>,
    pub(crate) brief: String,
    pub(crate) want: Option<Want>,
    pub(crate) accepted: Option<Accepted>,
    made: u32,
    current: PathBuf,
    /// Whether a harness has run in `current`.
    used: bool,
}

impl Folders {
    pub(crate) fn new(
        out: PathBuf,
        inputs: Vec<(String, Vec<u8>)>,
        brief: String,
        want: Option<Want>,
    ) -> Self {
        Folders {
            out,
            inputs,
            brief,
            want,
            accepted: None,
            made: 0,
            current: PathBuf::new(),
            used: true,
        }
    }

    /// A folder no harness has run in, holding the original brief and inputs.
    pub(crate) fn fresh(&mut self) -> Result<PathBuf> {
        if !self.used {
            return Ok(self.current.clone());
        }
        self.made += 1;
        let work = self.out.join(match self.made {
            1 => "work".to_owned(),
            n => format!("work{n}"),
        });
        create_dir_0700(&work)?;
        for (path, bytes) in &self.inputs {
            let dest = work.join("inputs").join(path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            std::fs::write(&dest, bytes)
                .with_context(|| format!("cannot write {}", dest.display()))?;
        }
        // In the working directory: some harnesses are given the name of the brief, and the
        // cage shows them no other place.
        let brief = work.join("brief.md");
        std::fs::write(&brief, &self.brief)
            .with_context(|| format!("cannot write {}", brief.display()))?;
        if self.want.is_some() {
            create_dir_0700(&work.join("files"))?;
        }
        self.current = std::fs::canonicalize(&work)
            .with_context(|| format!("cannot resolve {}", work.display()))?;
        self.used = false;
        Ok(self.current.clone())
    }
}

impl crate::run::AttemptHooks for Folders {
    fn folder(&mut self) -> Result<PathBuf> {
        self.fresh()
    }

    fn judge(&mut self, record: &mut RunRecord, answer: &mut Option<String>) {
        self.used = true;
        // No gate result: the harness itself failed, so there is nothing to accept.
        let (Some(want), Some(_)) = (&self.want, &record.gate) else {
            return;
        };
        // For files the files are the answer, so words or no words decide nothing.
        *answer = None;
        let verdict = collect(&self.current, want);
        let pass = verdict.is_ok();
        record.pass = pass;
        record.winner = pass;
        record.gate = Some(if pass { "pass" } else { "fail" }.to_owned());
        record.error = (!pass).then(|| ErrorInfo::new(ErrorKind::GateFailed));
        match verdict {
            Ok(found) => self.accepted = Some(Accepted(found)),
            Err(why) => eprintln!("cai job: attempt {}: {why}", record.attempt),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(bytes: &[u8]) -> Option<(u32, u32)> {
        measure(bytes).and_then(|m| m.size)
    }

    fn webp(fourcc: &[u8], body: &[u8]) -> Vec<u8> {
        [b"RIFF\0\0\0\0WEBP".as_slice(), fourcc, &[0; 4], body].concat()
    }

    #[test]
    fn picture_sizes_come_from_the_header() {
        let png = [
            b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".as_slice(),
            &640u32.to_be_bytes(),
            &360u32.to_be_bytes(),
        ]
        .concat();
        assert_eq!(size(&png), Some((640, 360)));
        assert_eq!(size(&png[..20]), None);
        // An application segment before the frame header, height before width.
        let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xc2\0\x11\x08\x01\x68\x02\x80";
        assert_eq!(size(jpeg), Some((640, 360)));
        assert_eq!(size(&jpeg[..10]), None);
        assert_eq!(size(b"\xff\xd8\xff\xd9"), None);
        let lossy = webp(b"VP8 ", b"\0\0\0\x9d\x01\x2a\x80\x02\x68\x01");
        assert_eq!(size(&lossy), Some((640, 360)));
        let bits = (639u32 | (359 << 14)).to_le_bytes();
        let lossless = webp(b"VP8L", &[&[0x2f][..], &bits].concat());
        assert_eq!(size(&lossless), Some((640, 360)));
        let extended = webp(b"VP8X", b"\0\0\0\0\x7f\x02\0\x67\x01\0");
        assert_eq!(size(&extended), Some((640, 360)));
        assert_eq!(size(&webp(b"ALPH", &[0; 12])), None);
    }

    #[test]
    fn sound_lengths_come_from_the_header_where_they_can() {
        let wav = [
            b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x64\0\0\0\x64\0\0\0\x01\0\x08\0"
                .as_slice(),
            b"data\xc8\0\0\0",
            &[0; 200],
        ]
        .concat();
        assert_eq!(measure(&wav).unwrap().seconds, Some(2.0));
        assert_eq!(measure(&wav[..wav.len() - 100]).unwrap().seconds, Some(1.0));
        // 1000 samples a second, 2500 samples.
        let packed = ((1000u64 << 44) | 2500).to_be_bytes();
        let flac = [b"fLaC\0\0\0\x22".as_slice(), &[0; 10], &packed].concat();
        assert_eq!(measure(&flac).unwrap().seconds, Some(2.5));
        assert_eq!(measure(b"ID3\x04\0").unwrap().seconds, None);
    }

    #[test]
    fn types_are_told_from_the_first_bytes_only() {
        for (bytes, want) in [
            (&b"OggS\0"[..], Some("audio/ogg")),
            (b"\xff\xfb\x90\0", Some("audio/mpeg")),
            (b"\0\0\0\x18ftypisom", Some("video/mp4")),
            (b"\x1a\x45\xdf\xa3\x42\x82\x84webm", Some("video/webm")),
            (b"\0\0\0\x18ftypavif", None),
            (b"\x1a\x45\xdf\xa3\x42\x82\x88matroska", None),
            (b"\xff\xf1\x50\x80", None),
            (b"a picture, honestly", None),
            (b"", None),
        ] {
            assert_eq!(media_type(bytes), want, "{bytes:?}");
        }
    }

    #[test]
    fn names_are_made_plain_and_stay_apart() {
        let mut taken = BTreeSet::new();
        assert_eq!(safe_name(b"cover-1.png", &taken), "cover-1.png");
        assert_eq!(safe_name(b"..a b\n.png", &taken), "a_b_.png");
        assert_eq!(safe_name(b"...", &taken), "file");
        taken.insert("a_.png".to_owned());
        assert_eq!(safe_name(b"a?.png", &taken), "a_-2.png");
        assert!(safe_name(&[b'x'; 250], &taken).len() <= 100);
    }
}
