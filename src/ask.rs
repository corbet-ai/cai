//! The short form of `cai job`: an order in flags instead of a request file.
//!
//! A request file has twelve fields that must be there, four of them ids and one a hash. That is
//! right for a program that keeps its own books, and too much for somebody with one text to be
//! worked on. Here a few flags are made into the same request, so both forms pass the same checks
//! and leave the same lines in the journal and the same result.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use cai_m::{InputKind, Zone};
use caip::KindEntry;
use serde_json::{Value, json};

use crate::job::sha256_hex;
use crate::job_files::{known_types, media_type_of, needs_of};

/// What the flags say.
#[derive(Debug, Clone)]
pub struct Ask {
    pub kind: String,
    pub zone: Zone,
    /// The file that says what is to be done; `-` is standard input. A kind whose model takes no
    /// text can do without.
    pub brief: Option<PathBuf>,
    /// Files the model is given besides, each `FILE` or `FILE=what it is for`.
    pub inputs: Vec<String>,
    pub tier: Option<String>,
    pub model: Option<String>,
    pub exclude_makers: Vec<String>,
    pub seed: Option<u64>,
    /// Media types of files that must come back, any of them. Empty: the answer is text.
    pub want: Vec<String>,
    pub count: Option<u64>,
    pub aspect: Option<String>,
    pub min_width: Option<u64>,
    /// What is spoken: in the sound or film that is wanted, else in the recordings handed over.
    pub language: Option<String>,
    /// Who speaks: one name, or in a talk `SPEAKER=NAME` for each.
    pub voice: Vec<String>,
    /// How a text is spoken.
    pub manner: Option<String>,
}

/// A file that goes with an order.
#[derive(Debug, Clone)]
pub(crate) struct InputFile {
    /// In the request; in the folder of the model it lies below `inputs/`.
    pub(crate) path: String,
    pub(crate) media_type: String,
    pub(crate) role: String,
    /// What is spoken in a recording, where the sender said so.
    pub(crate) language: Option<String>,
    pub(crate) bytes: Vec<u8>,
}

/// The files of an order, read once: what was checked is what the model gets.
pub(crate) struct Files {
    pub(crate) brief: Vec<u8>,
    pub(crate) inputs: Vec<InputFile>,
}

impl Ask {
    /// The request these flags stand for, with its files. All ids come from the id of the job.
    pub(crate) fn request(self, job_id: &str, kinds: &[KindEntry]) -> Result<(Value, Files)> {
        let kind = kinds.iter().find(|kind| kind.id == self.kind);
        let wordless = kind.filter(|kind| kind.modalities_in.iter().all(|what| what != "text"));
        let brief = match (&self.brief, wordless) {
            // The most natural slip is to give the text itself.
            (Some(file), _) => read(file)
                .map_err(|e| anyhow!("{e:#}; --brief names a file, and \"-\" is standard input"))?,
            // There is nothing to tell such a model. The contract wants a brief all the same.
            (None, Some(kind)) => format!("{}\n", kind.label).into_bytes(),
            (None, None) => bail!("--brief is missing: the file that says what is to be done"),
        };
        if brief.iter().all(u8::is_ascii_whitespace) {
            bail!("the brief is empty");
        }
        let mut inputs: Vec<InputFile> = Vec::new();
        for said in &self.inputs {
            let input = input(said)?;
            // They lie side by side in the folder of the model.
            if inputs.iter().any(|other| other.path == input.path) {
                bail!(
                    "two inputs are called {}: give one another name",
                    input.path
                );
            }
            inputs.push(input);
        }
        let mut wanted_language = None;
        if let Some(language) = self.language {
            let speaks = |name: &String| name.starts_with("audio/") || name.starts_with("video/");
            if self.want.iter().any(speaks) {
                wanted_language = Some(language);
            } else {
                let mut recordings = inputs.iter_mut().filter(|file| is_a_recording(file));
                let first = recordings.next().context(
                    "--language says what is spoken: in a recording that comes with --input, or in \
                     the sound or film of --want",
                )?;
                first.language = Some(language.clone());
                recordings.for_each(|file| file.language = Some(language.clone()));
            }
        }
        let mut request = json!({
            "version": 1,
            "request_id": format!("r-{}", job_id.strip_prefix("o-").unwrap_or(job_id)),
            "order_id": job_id,
            "slice_id": job_id,
            "item_id": job_id,
            "step": "build",
            "kind": self.kind,
            "wait": "now-any-tier",
            "zone": self.zone.as_str(),
            "exclude_makers": self.exclude_makers,
            "exclude_sessions": [],
            "brief": {"path": "brief.md", "sha256": sha256_hex(&brief)},
            "inputs": inputs
                .iter()
                .map(|file| {
                    let mut said = json!({
                        "path": file.path,
                        "sha256": sha256_hex(&file.bytes),
                        "media_type": file.media_type,
                        "role": file.role,
                    });
                    if let Some(language) = &file.language {
                        said["language"] = language.as_str().into();
                    }
                    said
                })
                .collect::<Vec<_>>(),
        });
        // Only what was said: an empty wish would be a wish.
        let mut say = |field: &str, value: Option<Value>| {
            if let Some(value) = value {
                request[field] = value;
            }
        };
        say("tier", self.tier.map(Value::from));
        say("model", self.model.map(Value::from));
        say("seed", self.seed.map(Value::from));
        if self.want.is_empty() {
            let looks = self.count.is_some() || self.aspect.is_some() || self.min_width.is_some();
            if looks || !self.voice.is_empty() || self.manner.is_some() {
                bail!(
                    "--count, --aspect, --min-width, --voice and --manner describe files: say with \
                     --want of which type ({})",
                    known_types()
                );
            }
        } else {
            let mut want = json!({
                "media_types": self.want,
                "count": self.count.unwrap_or(1),
            });
            if let Some(aspect) = self.aspect {
                want["aspect"] = aspect.into();
            }
            if let Some(pixels) = self.min_width {
                want["min_width"] = pixels.into();
            }
            if let Some(language) = wanted_language {
                want["language"] = language.into();
            }
            if let Some((field, who)) = voices(&self.voice)? {
                want[field] = who;
            }
            if let Some(manner) = self.manner {
                want["manner"] = manner.into();
            }
            request["want"] = want;
        }
        Ok((request, Files { brief, inputs }))
    }
}

/// What `--voice` says, and the field of `want` it belongs to: `voice` for one, `speakers` for a
/// talk.
fn voices(said: &[String]) -> Result<Option<(&'static str, Value)>> {
    let pairs: Vec<Option<(&str, &str)>> = said.iter().map(|one| one.split_once('=')).collect();
    let speakers: BTreeMap<&str, &str> = pairs.iter().flatten().copied().collect();
    match said {
        [] => Ok(None),
        [one] if pairs == [None] => Ok(Some(("voice", one.as_str().into()))),
        // Nobody twice, and nobody without a name among the others.
        all if all.len() > 1 && speakers.len() == all.len() => {
            Ok(Some(("speakers", json!(speakers))))
        }
        _ => bail!("--voice is one NAME, or for a talk SPEAKER=NAME for each"),
    }
}

/// Whether a file is one for a model that listens: neither a text nor a picture nor a PDF.
fn is_a_recording(file: &InputFile) -> bool {
    needs_of([file.bytes.as_slice()], Some(InputKind::Audio)).kinds == [InputKind::Audio]
}

/// `FILE`, or `FILE=what it is for`. A file whose own name has a `=` in it is found first.
fn input(said: &str) -> Result<InputFile> {
    let cut = said
        .match_indices('=')
        .map(|(at, _)| (&said[..at], said[at + 1..].trim()))
        .find(|(path, _)| Path::new(path).exists());
    let (path, role) = match cut {
        Some((path, role)) if !Path::new(said).exists() && !role.is_empty() => (path, role),
        _ => (said, "input"),
    };
    let path = Path::new(path);
    if path.is_dir() {
        bail!("{} is a folder: name the files in it", path.display());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("{} has no name that can be passed on", path.display()))?;
    let bytes = read(path)?;
    Ok(InputFile {
        path: name.to_owned(),
        media_type: media_type_of(path, &bytes).to_owned(),
        role: role.to_owned(),
        language: None,
        bytes,
    })
}

fn read(path: &Path) -> Result<Vec<u8>> {
    if path == Path::new("-") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .context("cannot read standard input")?;
        return Ok(bytes);
    }
    std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(brief: PathBuf) -> Ask {
        Ask {
            kind: "text-generation".into(),
            zone: Zone::Public,
            brief: Some(brief),
            inputs: Vec::new(),
            tier: None,
            model: None,
            exclude_makers: Vec::new(),
            seed: None,
            want: Vec::new(),
            count: None,
            aspect: None,
            min_width: None,
            language: None,
            voice: Vec::new(),
            manner: None,
        }
    }

    /// The request of `ask`, with the kinds of work as they are.
    fn asked(ask: Ask) -> Result<(Value, Files)> {
        ask.request("o-7-1", &caip::built_in_kinds().unwrap())
    }

    #[test]
    fn flags_make_a_request_the_contract_accepts() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let brief = file("order.md", b"Say hello.\n");
        let faults = |request: &Value| caic::work_contract::faults("job-request", request).unwrap();

        let (request, files) = asked(ask(brief.clone())).unwrap();
        assert_eq!(faults(&request), Vec::<String>::new());
        assert_eq!(request["request_id"], "r-7-1");
        assert_eq!(request["brief"]["sha256"], sha256_hex(b"Say hello.\n"));
        assert_eq!(files.brief, b"Say hello.\n");
        // What was not said is not in the request.
        for field in ["tier", "model", "seed", "want"] {
            assert_eq!(request.get(field), None, "{field}");
        }

        let logo = file("logo.svg", b"<svg/>");
        let odd = file("a=b.txt", b"text");
        let mut full = ask(brief.clone());
        full.inputs = vec![
            format!("{}=the logo, colour=blue", logo.display()),
            odd.display().to_string(),
        ];
        full.tier = Some("high".into());
        full.model = Some("m1".into());
        full.want = vec!["image/png".into(), "image/webp".into()];
        full.aspect = Some("16:9".into());
        full.min_width = Some(1280);
        let (request, _) = asked(full).unwrap();
        assert_eq!(faults(&request), Vec::<String>::new());
        assert_eq!(request["inputs"][0]["path"], "logo.svg");
        assert_eq!(request["inputs"][0]["media_type"], "image/svg+xml");
        assert_eq!(request["inputs"][0]["role"], "the logo, colour=blue");
        assert_eq!(request["inputs"][1]["path"], "a=b.txt");
        assert_eq!(request["inputs"][1]["role"], "input");
        assert_eq!(request["want"]["count"], 1);

        // A slip is found by the same check a request file passes, and named.
        let mut slip = ask(brief);
        slip.want = vec!["png".into()];
        slip.aspect = Some("wide".into());
        let (request, _) = asked(slip).unwrap();
        let named = faults(&request);
        assert!(
            named.iter().any(|f| f.starts_with("want.media_types.0: ")),
            "{named:?}"
        );
        assert!(
            named.iter().any(|f| f.starts_with("want.aspect: \"wide\"")),
            "{named:?}"
        );
    }

    #[test]
    fn what_cannot_be_an_order_is_said_in_words() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("order.md");
        std::fs::write(&brief, " \n").unwrap();
        let why = |ask: Ask| format!("{:#}", asked(ask).err().unwrap());
        assert_eq!(why(ask(brief.clone())), "the brief is empty");
        std::fs::write(&brief, "Draw a hat.").unwrap();

        let mut shape = ask(brief.clone());
        shape.aspect = Some("1:1".into());
        assert!(why(shape).contains("say with --want of which type (image/png, "));

        let mut twice = ask(brief.clone());
        std::fs::create_dir(dir.path().join("more")).unwrap();
        for at in ["a.txt", "more/a.txt"] {
            std::fs::write(dir.path().join(at), "x").unwrap();
            twice.inputs.push(dir.path().join(at).display().to_string());
        }
        assert!(why(twice).starts_with("two inputs are called a.txt"));

        let mut folder = ask(brief);
        folder.inputs = vec![dir.path().join("more").display().to_string()];
        assert!(why(folder).ends_with("more is a folder: name the files in it"));
        let slip = why(ask("Write a line.".into()));
        assert!(slip.starts_with("cannot read Write a line.: "), "{slip}");
        assert!(slip.contains("--brief names a file"), "{slip}");

        let mut silent = ask(dir.path().join("order.md"));
        silent.language = Some("de".into());
        silent.inputs = vec![dir.path().join("a.txt").display().to_string()];
        assert!(why(silent.clone()).starts_with("--language says what is spoken: "));
        silent.brief = None;
        assert!(why(silent).starts_with("--brief is missing: "));
    }

    #[test]
    fn a_text_is_spoken_by_one_voice_or_by_everybody_with_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let brief = dir.path().join("talk.txt");
        std::fs::write(&brief, "Anna: Hello.\nBen: Hello.\n").unwrap();
        let spoken = |voices: &[&str]| {
            let mut order = ask(brief.clone());
            order.kind = "text-to-speech".into();
            order.want = vec!["audio/flac".into()];
            order.voice = voices.iter().map(|voice| (*voice).to_owned()).collect();
            order.manner = Some("calm".into());
            let (request, _) = asked(order)?;
            let faults = caic::work_contract::faults("job-request", &request).unwrap();
            assert_eq!(faults, Vec::<String>::new());
            assert_eq!(request["want"]["manner"], "calm");
            anyhow::Ok([
                request["want"]["voice"].clone(),
                request["want"]["speakers"].clone(),
            ])
        };
        assert_eq!(spoken(&[]).unwrap(), [Value::Null, Value::Null]);
        assert_eq!(spoken(&["kore"]).unwrap(), [json!("kore"), Value::Null]);
        assert_eq!(
            spoken(&["Ben=puck", "Anna=kore"]).unwrap(),
            [Value::Null, json!({"Anna": "kore", "Ben": "puck"})]
        );
        for slip in [
            &["Ben=puck"][..],
            &["kore", "puck"],
            &["Ben=puck", "kore"],
            &["Ben=puck", "Ben=kore"],
        ] {
            let why = spoken(slip).unwrap_err().to_string();
            assert!(why.starts_with("--voice is one NAME, or "), "{slip:?}");
        }

        let mut words = ask(brief);
        words.manner = Some("calm".into());
        let why = asked(words).err().unwrap().to_string();
        assert!(why.contains("--manner describe files: say with --want"));
    }

    #[test]
    fn a_recording_needs_no_words_and_may_come_with_its_language() {
        let dir = tempfile::tempdir().unwrap();
        // Neither is of a type that is told from its first bytes, and the second has no ending.
        let files = ["talk.m4a", "talk"].map(|name| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"\0\0\0\x18ftypM4A \xff\0").unwrap();
            path.display().to_string()
        });
        let mut order = ask(PathBuf::new());
        order.kind = "automatic-speech-recognition".into();
        order.brief = None;
        order.inputs = files.to_vec();
        order.language = Some("de-CH".into());
        let (request, read) = asked(order.clone()).unwrap();
        let faults = caic::work_contract::faults("job-request", &request).unwrap();
        assert_eq!(faults, Vec::<String>::new());
        assert_eq!(read.brief, b"Automatic Speech Recognition\n");
        for at in 0..2 {
            assert_eq!(request["inputs"][at]["language"], "de-CH");
        }
        // Of a sound that is to be made it is a wish.
        order.want = vec!["audio/wav".into()];
        let (request, _) = asked(order).unwrap();
        assert_eq!(request["want"]["language"], "de-CH");
        assert_eq!(request["inputs"][0].get("language"), None);
    }
}
