//! The part of `cai job` that deals with files: the working folder of each
//! attempt, the wishes of `want`, and the look at what the harness left in
//! `files/`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use cai_m::{InputKind, Offer};
use caih::error::{ErrorInfo, ErrorKind};
use caip::prompt::{PromptLimits, PromptSheet};
use caiu::RunRecord;
use rustix::fs::{Dir, Mode, OFlags, open, openat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ask::InputFile;
use crate::job::{create_dir_0700, sha256_hex};

/// The media types a file that comes back can be checked for, each with the ending of its name.
const TYPES: [(&str, &str); 18] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/svg+xml", "svg"),
    ("audio/mpeg", "mp3"),
    ("audio/wav", "wav"),
    ("audio/flac", "flac"),
    ("audio/ogg", "ogg"),
    ("video/mp4", "mp4"),
    ("video/webm", "webm"),
    ("application/pdf", "pdf"),
    ("application/json", "json"),
    ("text/html", "html"),
    ("text/markdown", "md"),
    ("text/csv", "csv"),
    ("text/css", "css"),
    ("text/vtt", "vtt"),
    ("text/plain", "txt"),
];

/// Of these a file's own bytes say no more than that it is text.
const PLAIN_TEXTS: [&str; 4] = ["text/markdown", "text/csv", "text/css", "text/plain"];

/// The media types that can be asked for, as one line.
pub(crate) fn known_types() -> String {
    TYPES.map(|(name, _)| name).join(", ")
}

/// Those of them that a kind of work makes, given its `modalities_out`.
pub(crate) fn types_of(made: &[String]) -> String {
    let names = TYPES.into_iter().map(|(name, _)| name);
    names
        .filter(|name| is_one_of(name, made))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether a media type is one of the modalities, as the kinds of work call them.
fn is_one_of(name: &str, modalities: &[String]) -> bool {
    let class = name.split('/').next().unwrap_or_default();
    modalities.iter().any(|what| match what.as_str() {
        // The one that is called otherwise there.
        "3d" => class == "model",
        what => class == what,
    })
}

/// The media type of a file somebody hands in: what its bytes say, and where they only say that
/// it is text, what the ending of its name says.
pub(crate) fn media_type_of(path: &Path, bytes: &[u8]) -> &'static str {
    let ending = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let named = TYPES
        .iter()
        .find(|(_, known)| ending.eq_ignore_ascii_case(known))
        .map(|(name, _)| (*name).to_owned());
    let named: Vec<String> = named.into_iter().collect();
    media_type(bytes, &named).unwrap_or("application/octet-stream")
}

/// The most `caig ask` sends along with a question.
const SENT_ALONG_BYTES: usize = 20 << 20;

/// How many tokens a picture may take. The figures of the makers differ; this is the highest.
const PICTURE_TOKENS: u64 = 5_000;

/// What an order needs of a model because of the files that come with it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct InputNeeds {
    /// What the model has to be able to read besides text.
    pub(crate) kinds: Vec<InputKind>,
    /// Whether every file can go along with a question. One that cannot is only of use to a
    /// model with tools, which opens it with a program.
    pub(crate) can_go_along: bool,
    /// How much of the model's context they fill, about.
    pub(crate) tokens: u64,
}

/// About how many tokens a text of so many bytes is. English takes four bytes for one, source
/// code and most other scripts three or fewer: rather a model too large than one that breaks off.
pub(crate) fn tokens_of_text(bytes: usize) -> u64 {
    bytes as u64 / 3
}

/// What the files of an order ask of a model. The bytes decide, as they do in `caig ask`; the
/// media type a request names is the word of its sender.
///
/// `other` is what a file is to the kind of work that is neither text nor a picture nor a PDF:
/// sound for one that works on recordings, `None` for one that has no use for it. It is not
/// guessed from the bytes, because the containers of sound and film are many and the program that
/// opens them knows more of them than we do.
pub(crate) fn needs_of<'f>(
    files: impl IntoIterator<Item = &'f [u8]>,
    other: Option<InputKind>,
) -> InputNeeds {
    let mut needs = InputNeeds {
        kinds: Vec::new(),
        can_go_along: true,
        tokens: 0,
    };
    let mut bytes = 0;
    for file in files {
        let kind = match binary_type(file) {
            Some("application/pdf") => {
                // Its pages are read as pictures too, and nothing outside says how many there
                // are: a page seldom takes less than 60 kB.
                needs.tokens += PICTURE_TOKENS.max(file.len() as u64 / 20);
                InputKind::Pdf
            }
            Some(name) if name.starts_with("image/") => {
                needs.tokens += PICTURE_TOKENS;
                InputKind::Image
            }
            None if file.starts_with(b"GIF8") => {
                needs.tokens += PICTURE_TOKENS;
                InputKind::Image
            }
            None if file.is_empty() || text_type(file, &[]).is_some() => {
                bytes += file.len();
                needs.tokens += tokens_of_text(file.len());
                continue;
            }
            // Sound, film, office files, archives: they lie in the folder, for a model that has the
            // tools to open them, or for the program that is made for them.
            _ => match other {
                Some(kind) => {
                    if !needs.kinds.contains(&kind) {
                        needs.kinds.push(kind);
                    }
                    continue;
                }
                None => {
                    needs.can_go_along = false;
                    continue;
                }
            },
        };
        bytes += file.len();
        if !needs.kinds.contains(&kind) {
            needs.kinds.push(kind);
        }
    }
    needs.can_go_along &= bytes <= SENT_ALONG_BYTES;
    needs
}

/// `want` of a request, already checked against its schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// In a talk: everybody by the name the text calls them, with their voice.
    speakers: Option<BTreeMap<String, String>>,
    /// How a text is spoken. It cannot stand in the brief, which is the text itself.
    manner: Option<String>,
}

impl Want {
    /// False when no file could ever be accepted, so nothing should be spent on it.
    pub(crate) fn can_be_checked(&self) -> bool {
        self.media_types
            .iter()
            .any(|t| TYPES.iter().any(|(known, _)| known == t))
    }

    /// Whether what is wanted, or part of it, is what a kind of work makes.
    pub(crate) fn is_of(&self, made: &[String]) -> bool {
        self.media_types.iter().any(|name| is_one_of(name, made))
    }

    /// Whether the answer of a model can be the wanted file: one file, of a type that is text.
    pub(crate) fn can_be_an_answer(&self) -> bool {
        let is_text = |name: &String| {
            name.starts_with("text/")
                || matches!(name.as_str(), "application/json" | "image/svg+xml")
        };
        self.count == 1 && self.media_types.iter().all(is_text)
    }

    /// The section added at the end of the brief. A model with tools puts the files into a
    /// folder; one that is asked directly has no folder, its answer is the file.
    fn brief_section(&self, seed: Option<u64>, tools: bool) -> String {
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
        add(self.speakers.as_ref().map(|all| {
            let all = all.iter().map(|(who, voice)| format!("{who} = {voice}"));
            format!("voices: {}", all.collect::<Vec<_>>().join(", "))
        }));
        add(self
            .manner
            .as_ref()
            .map(|m| format!("manner of speaking: {m}")));
        add(seed.map(|n| format!("seed: {n}")));
        let mut out = String::from("\n\nFiles to hand back:\n");
        for line in lines {
            out.push_str(&format!("- {line}\n"));
        }
        out.push_str(if tools {
            "Put the finished files into the folder `files/` of the working directory. \
             Put nothing else there.\n"
        } else {
            "Your answer is taken as this file, whole and unchanged: write its content and nothing \
             else, no words before or after it and no code fence around it.\n"
        });
        out
    }

    /// Every wish a file misses, as far as it can be measured, each as
    /// `<field of want>: <measured>, wanted <asked for>`. All of them and not the first only: who
    /// orders again has to know the whole distance.
    fn misses(&self, m: &Measured) -> Vec<String> {
        if !self.media_types.iter().any(|t| t == m.media_type) {
            // Of another type nothing else can be compared.
            let wanted = self.media_types.join(" or ");
            return vec![format!("media_types: {}, wanted {wanted}", m.media_type)];
        }
        let mut missed = match m.size {
            Some((w, h)) => self.size_misses(w, h),
            // A drawing has no pixels to count.
            None if m.media_type.starts_with("image/") && m.media_type != "image/svg+xml" => {
                vec!["the size of a picture cannot be read from its header".to_owned()]
            }
            None => Vec::new(),
        };
        if let (Some(want), Some(got)) = (self.seconds, m.seconds)
            && (got - want).abs() > want * 0.05
        {
            missed.push(format!("seconds: {got:.2}, wanted {want}"));
        }
        missed
    }

    /// The part of [`Want::misses`] about pixels, also used for a size that is only expected.
    fn size_misses(&self, w: u32, h: u32) -> Vec<String> {
        let mut missed = Vec::new();
        if let Some(a) = &self.aspect
            && !ratio(a).is_some_and(|r| same_shape(f64::from(w) / f64::from(h), r))
        {
            missed.push(format!("aspect: {w}x{h}, wanted {a}"));
        }
        let (w, h) = (u64::from(w), u64::from(h));
        if let Some(n) = self.min_width.filter(|&n| w < n) {
            missed.push(format!("min_width: {w}, wanted {n}"));
        }
        if let Some(n) = self.width.filter(|&n| w != n) {
            missed.push(format!("width: {w}, wanted {n}"));
        }
        if let Some(n) = self.height.filter(|&n| h != n) {
            missed.push(format!("height: {h}, wanted {n}"));
        }
        missed
    }

    /// Why the model of this sheet can never hand back what is wanted for a brief of so many
    /// characters; `None` where it can, or where nobody knows. Weighed is what is fixed before it
    /// starts. The media types in a sheet are only what came back so far, so they turn nobody down.
    pub(crate) fn out_of_reach(&self, sheet: &PromptSheet, characters: usize) -> Option<String> {
        // A brief that is spoken aloud is the length of the sound, and a model that comes to its
        // end leaves out sentences without a word about it.
        if let Some(most) = sheet.limits.prompt_chars
            && characters as u64 > most
        {
            return Some(format!(
                "the brief has {characters} characters, and {most} is the most it takes: give it in parts"
            ));
        }
        if self.seconds.is_some() && sheet.cannot.iter().any(|what| what == "seconds") {
            return Some("how long it gets cannot be set".to_owned());
        }
        self.no_such_shape(&sheet.limits)
    }

    /// The part of [`Want::out_of_reach`] about shape and size: the tool that draws fixes them.
    fn no_such_shape(&self, limits: &PromptLimits) -> Option<String> {
        let makes = limits.aspects.as_deref()?;
        let (shape, said) = match (&self.aspect, self.width, self.height) {
            (Some(a), _, _) => (ratio(a)?, a.clone()),
            // An exact size is a shape too, also where nobody wrote it as one.
            (None, Some(w), Some(h)) => (w as f64 / h as f64, format!("{w}x{h}")),
            _ => return None,
        };
        let same = |a: &&String| ratio(a).is_some_and(|r| same_shape(r, shape));
        let Some(aspect) = makes.iter().find(same) else {
            return Some(format!("no shape {said}, only {}", makes.join(", ")));
        };
        let (w, h) = limits.size_of(aspect)?;
        let missed = self.size_misses(w, h);
        (!missed.is_empty()).then(|| format!("{aspect} comes as {w}x{h}: {}", missed.join("; ")))
    }
}

/// `16:9` as a number.
fn ratio(aspect: &str) -> Option<f64> {
    let (x, y) = aspect.split_once(':')?;
    Some(x.parse::<f64>().ok()? / y.parse::<f64>().ok()?)
}

/// One percent apart is the same shape: whole pixels seldom hit one exactly.
fn same_shape(got: f64, want: f64) -> bool {
    (got - want).abs() <= want * 0.01
}

const NO_TYPE: &str = "a file has no media type that is recognised";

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

/// What a file is. The bytes decide; only where they say no more than "text" does it pass as the
/// kind of text that was `wanted`.
fn media_type(b: &[u8], wanted: &[String]) -> Option<&'static str> {
    binary_type(b).or_else(|| text_type(b, wanted))
}

fn text_type(b: &[u8], wanted: &[String]) -> Option<&'static str> {
    let text = std::str::from_utf8(b).ok()?;
    if text.contains('\0') || text.trim().is_empty() {
        return None;
    }
    match first_tag(text).as_str() {
        "svg" => return Some("image/svg+xml"),
        "html" => return Some("text/html"),
        _ => {}
    }
    let head = text.trim_start_matches('\u{feff}').strip_prefix("WEBVTT");
    if head.is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\n', '\r'])) {
        return Some("text/vtt");
    }
    let asked = |name: &str| wanted.iter().any(|w| w == name);
    if asked("application/json") && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok() {
        return Some("application/json");
    }
    let plain = PLAIN_TEXTS.into_iter().find(|name| asked(name));
    plain.or(Some("text/plain"))
}

/// The name of the element a page or a drawing starts with, in lower case; `html` also where only
/// the document type names it. Empty for a text that starts with anything else.
fn first_tag(text: &str) -> String {
    let mut rest = text.trim_start_matches('\u{feff}').trim_start();
    loop {
        // What may stand before the first element.
        let end = if rest.starts_with("<!--") {
            "-->"
        } else if rest.starts_with("<?") {
            "?>"
        } else if rest.starts_with("<!") {
            ">"
        } else {
            break;
        };
        let Some((head, after)) = rest.split_once(end) else {
            return String::new();
        };
        if head.to_ascii_lowercase().starts_with("<!doctype html") {
            return "html".to_owned();
        }
        rest = after.trim_start();
    }
    let Some(tag) = rest.strip_prefix('<') else {
        return String::new();
    };
    let name = tag.split(|c: char| !c.is_ascii_alphanumeric()).next();
    name.unwrap_or("").to_ascii_lowercase()
}

/// The types that are told from a file's first bytes.
fn binary_type(b: &[u8]) -> Option<&'static str> {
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
    } else if at(0, b"%PDF-") {
        Some("application/pdf")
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

fn measure(b: &[u8], wanted: &[String]) -> Option<Measured> {
    let media_type = media_type(b, wanted)?;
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

/// Why what an attempt left is not taken. Never in words of the harness: a file is named by its
/// place, not by its name.
#[derive(Debug, PartialEq)]
pub(crate) enum Missed {
    /// So many files, where another number was ordered.
    Count(usize),
    Other(String),
}

impl Missed {
    fn told(&self, want: &Want) -> String {
        match self {
            Missed::Count(got) => {
                format!("count: {got} in the folder files/, wanted {}", want.count)
            }
            Missed::Other(why) => why.clone(),
        }
    }
}

impl From<&str> for Missed {
    fn from(why: &str) -> Self {
        Missed::Other(why.to_owned())
    }
}

/// Whether a model that left no file says that the service behind its tool failed, as one does
/// that has its pictures drawn by another: "reported a 503 (no capacity available) error". Its
/// words are looked at for these signs and never repeated.
fn tells_of_a_failed_service(said: &str) -> bool {
    let said = said.to_ascii_lowercase();
    let signs = ["no capacity", "overloaded", "unavailable", "exhausted"];
    signs.iter().any(|sign| said.contains(sign))
        || said
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| matches!(word, "429" | "500" | "502" | "503" | "504" | "529"))
}

/// Read what lies in `work/files`.
fn collect(work: &Path, want: &Want) -> std::result::Result<Vec<Found>, Missed> {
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
        return Err(Missed::Count(names.len()));
    }
    names.sort();
    let mut taken = BTreeSet::new();
    let mut found = Vec::new();
    let mut missed = Vec::new();
    for (at, raw) in names.into_iter().enumerate() {
        const ODD: &str = "files/ holds something that is not a plain file of its own";
        // NONBLOCK: a pipe under that name must not hold us up.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let name = OsString::from_vec(raw.clone());
        let fd = openat(&dir, &name, flags, Mode::empty()).map_err(|_| ODD)?;
        let mut file = std::fs::File::from(fd);
        let meta = file.metadata().map_err(|_| ODD)?;
        // A second name means the file may be one from elsewhere.
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(ODD.into());
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|_| ODD)?;
        let measured = measure(&bytes, &want.media_types).ok_or(NO_TYPE)?;
        let of_file = |why: String| match want.count {
            1 => why,
            _ => format!("file {}: {why}", at + 1),
        };
        missed.extend(want.misses(&measured).into_iter().map(of_file));
        let name = safe_name(&raw, &taken);
        taken.insert(name.clone());
        found.push(Found {
            name,
            bytes,
            measured,
        });
    }
    if missed.is_empty() {
        Ok(found)
    } else {
        Err(Missed::Other(missed.join("; ")))
    }
}

/// The content of an answer that is to be a file: without the code fence that some models put
/// around it whatever they are told.
fn unfenced(answer: &str) -> &str {
    let text = answer.trim();
    let ticks = text.len() - text.trim_start_matches('`').len();
    let fence = &text[..ticks];
    let body = (ticks >= 3)
        .then(|| text[ticks..].strip_suffix(fence)?.split_once('\n'))
        .flatten();
    let Some((language, body)) = body.filter(|(_, body)| body.ends_with('\n')) else {
        return answer;
    };
    // Another fence inside means a text that begins and ends with a block of its own. Only where
    // the first line says that a Markdown text follows is it the text that has blocks.
    let one_block = !body
        .lines()
        .any(|line| line.trim_start().starts_with(fence));
    if one_block || matches!(language.trim(), "markdown" | "md") {
        body
    } else {
        answer
    }
}

/// The blocks of a text that stand between code fences, without the fences.
fn blocks(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    // Where the open block starts, and its fence.
    let mut open: Option<(usize, &str)> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let bare = line.trim();
        let ticks = &bare[..bare.len() - bare.trim_start_matches('`').len()];
        match open {
            // It ends with a fence at least as long as the one it began with, and nothing else.
            Some((start, fence)) if ticks == bare && ticks.len() >= fence.len() => {
                found.push(&text[start..at]);
                open = None;
            }
            None if ticks.len() >= 3 => open = Some((at + line.len(), ticks)),
            _ => {}
        }
        at += line.len();
    }
    found
}

/// Look at an answer that is to be a file.
fn accept_answer(answer: &str, want: &Want) -> std::result::Result<Accepted, String> {
    let look = |text: &str| accept_bytes(text.as_bytes().to_vec(), want);
    // Some models put a sentence before or after the file whatever they are told. A text may have
    // blocks of its own; of anything else a single block that fits is the file, and the rest talk.
    let is_text = |t: &String| matches!(t.as_str(), "text/plain" | "text/markdown");
    if !want.media_types.iter().any(is_text) {
        let mut fits = blocks(answer)
            .into_iter()
            .filter_map(|block| look(block).ok());
        if let (Some(file), None) = (fits.next(), fits.next()) {
            return Ok(file);
        }
    }
    look(unfenced(answer))
}

/// Look at content that came back as bytes, from the approval service or as an answer, the way
/// the files of a harness are looked at.
pub(crate) fn accept_bytes(bytes: Vec<u8>, want: &Want) -> std::result::Result<Accepted, String> {
    if want.count != 1 {
        return Err(format!("count: 1 from one call, wanted {}", want.count));
    }
    let measured = measure(&bytes, &want.media_types).ok_or(NO_TYPE)?;
    let missed = want.misses(&measured);
    if !missed.is_empty() {
        return Err(missed.join("; "));
    }
    let ending = TYPES
        .iter()
        .find(|(known, _)| *known == measured.media_type)
        .map_or("bin", |(_, ending)| ending);
    Ok(Accepted(vec![Found {
        name: format!("output.{ending}"),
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
        if want.speakers.is_some() {
            out.push("speakers");
        }
        if want.manner.is_some() {
            out.push("manner");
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
    pub(crate) kind: String,
    pub(crate) inputs: Vec<InputFile>,
    /// The brief as it came. Where a text is to be spoken it is that text, and nothing may be
    /// added to it.
    text: String,
    /// What is to be done, without the wishes for files: those are worded for each attempt.
    pub(crate) brief: String,
    pub(crate) seed: Option<u64>,
    pub(crate) want: Option<Want>,
    pub(crate) accepted: Option<Accepted>,
    made: u32,
    current: PathBuf,
    /// Whether a harness has run in `current`.
    used: bool,
    /// Whether the model of this attempt can write files; if not, its answer is the file.
    tools: bool,
    /// The wrong numbers of files that attempts have left so far.
    counts: Vec<usize>,
}

impl Folders {
    pub(crate) fn new(
        out: PathBuf,
        kind: String,
        inputs: Vec<InputFile>,
        text: String,
        brief: String,
        seed: Option<u64>,
        want: Option<Want>,
    ) -> Self {
        Folders {
            out,
            kind,
            inputs,
            text,
            brief,
            seed,
            want,
            accepted: None,
            made: 0,
            current: PathBuf::new(),
            used: true,
            tools: true,
            counts: Vec::new(),
        }
    }

    /// The number of files that three models have left where another one was ordered. They did
    /// what the brief says, and so would everybody after them. None at all is no such number:
    /// that is somebody who could not do it.
    fn asked_for(&self) -> Option<usize> {
        let last = *self.counts.last().filter(|&&n| n > 0)?;
        let alike = self.counts.iter().filter(|&&n| n == last).count();
        (alike >= 3).then_some(last)
    }

    /// The brief as a model with tools, or one without, has to read it.
    pub(crate) fn brief_for(&self, tools: bool) -> String {
        let mut brief = self.brief.clone();
        if let Some(want) = &self.want {
            brief.push_str(&want.brief_section(self.seed, tools));
        } else if let Some(seed) = self.seed {
            brief.push_str(&format!("\n\nSeed: {seed}\n"));
        }
        brief
    }

    /// A folder no harness has run in, holding the inputs as they came and the brief for a model
    /// with tools or without.
    pub(crate) fn fresh(&mut self, tools: bool) -> Result<PathBuf> {
        if self.used {
            self.make()?;
        }
        // Written anew each time: an attempt that did not start leaves its folder to the next,
        // and that one may go the other way. It lies in the working directory, since some
        // harnesses are given its name and the cage shows them no other place.
        self.tools = tools;
        let brief = self.current.join("brief.md");
        std::fs::write(&brief, self.brief_for(tools))
            .with_context(|| format!("cannot write {}", brief.display()))?;
        Ok(self.current.clone())
    }

    /// The order as data, beside the brief: for a program that does the work with a model which
    /// takes no instructions, and has to know which text or file, in which language, and what is to
    /// come back.
    fn order(&self) -> Value {
        let inputs = self.inputs.iter().map(|file| {
            json!({
                "path": format!("inputs/{}", file.path),
                "media_type": file.media_type,
                "role": file.role,
                "language": file.language,
            })
        });
        json!({
            "kind": self.kind,
            "brief": self.text,
            "inputs": inputs.collect::<Vec<_>>(),
            "want": self.want,
            "seed": self.seed,
        })
    }

    fn make(&mut self) -> Result<()> {
        self.made += 1;
        let work = self.out.join(match self.made {
            1 => "work".to_owned(),
            n => format!("work{n}"),
        });
        create_dir_0700(&work)?;
        for file in &self.inputs {
            let dest = work.join("inputs").join(&file.path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            std::fs::write(&dest, &file.bytes)
                .with_context(|| format!("cannot write {}", dest.display()))?;
        }
        let order = work.join("order.json");
        std::fs::write(&order, format!("{:#}\n", self.order()))
            .with_context(|| format!("cannot write {}", order.display()))?;
        if self.want.is_some() {
            create_dir_0700(&work.join("files"))?;
        }
        self.current = std::fs::canonicalize(&work)
            .with_context(|| format!("cannot resolve {}", work.display()))?;
        self.used = false;
        Ok(())
    }
}

impl crate::run::AttemptHooks for Folders {
    fn folder(&mut self, offer: &Offer) -> Result<PathBuf> {
        self.fresh(offer.tools)
    }

    fn judge(&mut self, record: &mut RunRecord, answer: &mut Option<String>) -> Option<String> {
        self.used = true;
        // No gate result: the harness itself failed, so there is nothing to accept.
        let (Some(want), Some(_)) = (&self.want, &record.gate) else {
            return None;
        };
        // Where files are wanted the files are the answer, so words or no words decide nothing.
        let said = answer.take();
        let verdict = match said.as_deref() {
            _ if self.tools => collect(&self.current, want).map(Accepted),
            Some(said) => accept_answer(said, want).map_err(Missed::Other),
            None => Err("the answer was empty".into()),
        };
        let pass = verdict.is_ok();
        let no_service = matches!(verdict, Err(Missed::Count(0)))
            && said.as_deref().is_some_and(tells_of_a_failed_service);
        record.pass = pass;
        record.winner = pass;
        record.gate = Some(if pass { "pass" } else { "fail" }.to_owned());
        record.error = (!pass).then(|| {
            ErrorInfo::new(match no_service {
                true => ErrorKind::ProviderError,
                false => ErrorKind::GateFailed,
            })
        });
        match verdict {
            Ok(found) => {
                self.accepted = Some(found);
                None
            }
            Err(missed) => {
                let mut why = missed.told(want);
                if no_service {
                    why.push_str(
                        ", and its model says that the provider failed or had no capacity",
                    );
                }
                if let Missed::Count(got) = missed {
                    self.counts.push(got);
                }
                if let Some(n) = self.asked_for() {
                    why.push_str(&format!(
                        ", as from two others before: the brief seems to ask for {n}, so nobody else is asked"
                    ));
                }
                Some(why)
            }
        }
    }

    fn hopeless(&self) -> bool {
        self.asked_for().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(bytes: &[u8]) -> Option<(u32, u32)> {
        measure(bytes, &[]).and_then(|m| m.size)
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
        assert_eq!(measure(&wav, &[]).unwrap().seconds, Some(2.0));
        let cut = measure(&wav[..wav.len() - 100], &[]).unwrap();
        assert_eq!(cut.seconds, Some(1.0));
        // 1000 samples a second, 2500 samples.
        let packed = ((1000u64 << 44) | 2500).to_be_bytes();
        let flac = [b"fLaC\0\0\0\x22".as_slice(), &[0; 10], &packed].concat();
        assert_eq!(measure(&flac, &[]).unwrap().seconds, Some(2.5));
        assert_eq!(measure(b"ID3\x04\0", &[]).unwrap().seconds, None);
    }

    #[test]
    fn types_are_told_from_the_first_bytes() {
        for (bytes, want) in [
            (&b"OggS\0"[..], Some("audio/ogg")),
            (b"\xff\xfb\x90\0", Some("audio/mpeg")),
            (b"\0\0\0\x18ftypisom", Some("video/mp4")),
            (b"\x1a\x45\xdf\xa3\x42\x82\x84webm", Some("video/webm")),
            (b"\0\0\0\x18ftypavif", None),
            (b"\x1a\x45\xdf\xa3\x42\x82\x88matroska", None),
            (b"\xff\xf1\x50\x80", None),
            (b"%PDF-1.7", Some("application/pdf")),
            (b"a picture, honestly", None),
            (b"", None),
        ] {
            assert_eq!(binary_type(bytes), want, "{bytes:?}");
        }
    }

    #[test]
    fn a_text_file_is_what_it_starts_with_or_else_what_was_asked_for() {
        let told = |text: &str, wanted: &str| {
            let wanted: Vec<String> = wanted.split(' ').map(str::to_owned).collect();
            media_type(text.as_bytes(), &wanted)
        };
        let drawing = "<?xml version=\"1.0\"?>\n<!-- a > b -->\n<svg viewBox=\"0 0 4 3\"/>";
        assert_eq!(told(drawing, "image/svg+xml"), Some("image/svg+xml"));
        // Its own bytes win over the wish.
        assert_eq!(told(drawing, "text/plain"), Some("image/svg+xml"));
        assert_eq!(
            told("\u{feff}<!DOCTYPE HTML>\n<title>x", "text/html"),
            Some("text/html")
        );
        assert_eq!(told("<HTML lang=en>", "text/html"), Some("text/html"));
        assert_eq!(
            told("{\"a\": [1]}\n", "application/json"),
            Some("application/json")
        );
        assert_eq!(told("{\"a\": [1}", "application/json"), Some("text/plain"));
        assert_eq!(
            told("# Title", "text/csv text/markdown"),
            Some("text/markdown")
        );
        assert_eq!(told("# Title", "image/png"), Some("text/plain"));
        assert_eq!(told("a\0b", "text/plain"), None);
        assert_eq!(told(" \n", "text/plain"), None);
        assert_eq!(told("<!-- never closed", "text/html"), Some("text/plain"));
    }

    #[test]
    fn a_file_handed_in_is_named_by_its_bytes_and_then_by_its_ending() {
        let of = |name: &str, bytes: &[u8]| media_type_of(Path::new(name), bytes);
        assert_eq!(of("notes.MD", b"# Notes"), "text/markdown");
        assert_eq!(of("notes", b"# Notes"), "text/plain");
        assert_eq!(of("photo.png", b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(of("data.json", b"{}"), "application/json");
        assert_eq!(of("odd.bin", b"\x00\x01"), "application/octet-stream");
    }

    #[test]
    fn a_fence_around_a_whole_answer_is_taken_off() {
        let svg = "<svg viewBox=\"0 0 4 3\"/>\n";
        for around in ["```svg\n{}```", "```\n{}```\n", "\n````xml\n{}````  \n"] {
            assert_eq!(unfenced(&around.replace("{}", svg)), svg, "{around}");
        }
        // A Markdown text with blocks of its own, in a fence that says so.
        let text = "# Title\n```sh\nls\n```\nEnd.\n";
        assert_eq!(unfenced(&format!("```markdown\n{text}```")), text);
        for whole in [
            "# Title\n",
            "```sh\nls\n```\nand then\n```sh\ncd\n```",
            "```sh\nls\n```\nEnd.\n",
            "```svg\n<svg/>",
            "```",
            "``````",
            "```svg <svg/>```",
            "",
        ] {
            assert_eq!(unfenced(whole), whole);
        }
    }

    #[test]
    fn talk_around_a_file_is_left_out() {
        let taken = |answer: &str, types: &[&str]| {
            let want = json!({"media_types": types, "count": 1});
            accept_answer(answer, &serde_json::from_value(want).unwrap())
                .map(|file| String::from_utf8(file.0[0].bytes.clone()).unwrap())
        };
        let svg = "<svg viewBox=\"0 0 4 3\"/>\n";
        let talk = format!("Here is the icon:\n\n```svg\n{svg}```\n\nShall I change it?\n");
        assert_eq!(taken(&talk, &["image/svg+xml"]).as_deref(), Ok(svg));
        assert_eq!(taken(svg, &["image/svg+xml"]).as_deref(), Ok(svg));
        // A list has no first bytes that tell it from talk.
        let list = "Sure!\n~~~\n```\na,b\n1,2\n```";
        assert_eq!(taken(list, &["text/csv"]).as_deref(), Ok("a,b\n1,2\n"));
        // The block that is no drawing is not in question, two drawings are.
        let shown = format!("Run\n```sh\nls\n```\nand get\n```\n{svg}```\n");
        assert_eq!(taken(&shown, &["image/svg+xml"]).as_deref(), Ok(svg));
        assert!(taken(&(talk.clone() + &talk), &["image/svg+xml"]).is_err());
        // Of a text the talk may be a part.
        assert_eq!(taken(&talk, &["text/markdown"]), Ok(talk));
    }

    #[test]
    fn blocks_end_with_the_fence_they_began_with() {
        assert_eq!(
            blocks("a\n```rs\nx\n```\n````\n```\ny\n````\n```\nnever closed\n"),
            ["x\n", "```\ny\n"]
        );
        assert!(blocks("no `code` here ```\n").is_empty());
    }

    #[test]
    fn only_what_a_model_can_read_goes_along_with_a_question() {
        let of = |files: &[&[u8]]| needs_of(files.iter().copied(), None);
        let text = of(&[&[b'a'; 300], b"{}", b""]);
        assert_eq!((text.kinds.len(), text.can_go_along), (0, true));
        assert_eq!(text.tokens, 100);
        let seen = of(&[
            b"\x89PNG\r\n\x1a\n",
            b"GIF89a",
            b"%PDF-1.7",
            b"<svg/>",
            b"\xff\xd8\xff",
        ]);
        assert_eq!(seen.kinds, [InputKind::Image, InputKind::Pdf]);
        assert!(seen.can_go_along);
        assert_eq!(seen.tokens, 4 * PICTURE_TOKENS + 2);
        // Sound and an archive: files for a program, and no model has to know their kind.
        for other in [&b"OggS\0"[..], b"PK\x03\x04\0"] {
            let needs = of(&[other]);
            assert_eq!((needs.kinds.len(), needs.can_go_along), (0, false));
        }
        assert!(!of(&[&vec![b'a'; SENT_ALONG_BYTES], b"b"]).can_go_along);
    }

    #[test]
    fn for_work_on_sound_every_other_file_is_a_recording() {
        // The last is a film, of which the sound is taken. The size is no matter: the program reads
        // it from the folder.
        let long = [b"OggS\0".as_slice(), &vec![0; SENT_ALONG_BYTES]].concat();
        let files: [&[u8]; 4] = [
            &long,
            b"\0\0\0\x18ftypM4A ",
            b"names: Ada",
            b"\x1a\x45\xdf\xa3\x88",
        ];
        let needs = needs_of(files, Some(InputKind::Audio));
        assert_eq!(needs.kinds, [InputKind::Audio]);
        assert!(needs.can_go_along);
        assert_eq!(needs.tokens, 3);
    }

    #[test]
    fn subtitles_are_told_by_their_first_word() {
        for (text, is) in [
            ("WEBVTT\n\n00:00.000 --> 00:01.000\nHello.\n", "text/vtt"),
            ("\u{feff}WEBVTT", "text/vtt"),
            ("WEBVTT is a format.", "text/vtt"),
            ("WEBVTTs are files.", "text/plain"),
            ("A WEBVTT file", "text/plain"),
        ] {
            assert_eq!(text_type(text.as_bytes(), &[]), Some(is), "{text}");
        }
    }

    #[test]
    fn an_answer_can_be_one_file_of_a_kind_of_text() {
        let want = |types: &[&str], count: u64| -> Want {
            serde_json::from_value(json!({"media_types": types, "count": count})).unwrap()
        };
        for types in [&["image/svg+xml"][..], &["text/html", "application/json"]] {
            assert!(want(types, 1).can_be_an_answer(), "{types:?}");
        }
        for (types, count) in [
            (&["image/png"][..], 1),
            (&["image/svg+xml", "image/png"], 1),
            (&["application/pdf"], 1),
            (&["text/html"], 2),
        ] {
            assert!(!want(types, count).can_be_an_answer(), "{types:?} {count}");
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
