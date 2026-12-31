//! What is on the market: every model of the public lists, with its price and everyone who sells it.
//!
//! The lists are some 14 MB and take a second to read. What is made of them is kept as one file in
//! the state directory, so that `cai offers` can name prices at once and without the network.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::caif::Allowance;
use crate::h::proc::{self, Spec};
use crate::i::{self, Model, Price};
use crate::m::{Catalog, Offer};
use crate::s::now_secs;
use crate::u::report::Used;

/// The public lists `caii` merges. They are fetched whole, so nobody there learns which model was
/// asked for.
const MODELS_DEV: &str = "https://models.dev/api.json";
const LITELLM: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";

const FILE: &str = "market.json";
/// Raised when the file comes to mean something else; a copy of another version is fetched anew.
const VERSION: u32 = 1;
/// How old the copy may be. Prices change by the week, not by the hour.
const RENEW_SECS: u64 = 24 * 3600;
/// How long nothing at all may come of a list before it is given up. One that only comes slowly is
/// waited for: over a telephone the lists take minutes.
const SILENT_SECS: u64 = 60;

/// What can be made besides words. Numbers, labels and plans are words to a model.
const MADE: [&str; 3] = ["image", "video", "audio"];

#[derive(Debug, Serialize, Deserialize)]
pub struct Market {
    version: u32,
    /// When the lists were fetched, in seconds since 1970.
    pub fetched_epoch: u64,
    /// In the order of their names.
    pub models: Vec<Model>,
}

impl Market {
    /// The copy in `state_dir`, however old. None where there is none that this `cai` can read.
    pub fn kept(state_dir: &Path) -> Option<Self> {
        let text = std::fs::read(state_dir.join(FILE)).ok()?;
        let market: Self = serde_json::from_slice(&text).ok()?;
        (market.version == VERSION).then_some(market)
    }

    /// The copy in `state_dir`, fetched anew when it is older than a day. Where that fails an old
    /// one still serves, and `say` hears why it is old.
    pub fn fresh(state_dir: &Path, say: impl Fn(&str)) -> Result<Self> {
        let kept = match Self::kept(state_dir) {
            Some(m) if now_secs().saturating_sub(m.fetched_epoch) <= RENEW_SECS => return Ok(m),
            old_or_none => old_or_none,
        };
        match (Self::fetch(), kept) {
            (Ok(market), _) => {
                // Where nothing can be written, the lists serve this one time.
                if let Err(why) = market.keep(state_dir) {
                    say(&format!("{why:#}"));
                }
                Ok(market)
            }
            (Err(why), Some(old)) => {
                say(&format!("{why:#}; these are the prices of an older copy"));
                Ok(old)
            }
            (Err(why), None) => Err(why),
        }
    }

    fn fetch() -> Result<Self> {
        let folder = tempfile::tempdir().context("no folder for the lists")?;
        let fetched_epoch = now_secs();
        let (models_dev, litellm) = std::thread::scope(|scope| {
            let other = scope.spawn(|| fetch_list(MODELS_DEV, &folder.path().join("models.dev")));
            let litellm = fetch_list(LITELLM, &folder.path().join("litellm"));
            let models_dev = other.join();
            (
                models_dev.unwrap_or_else(|p| std::panic::resume_unwind(p)),
                litellm,
            )
        });
        let day = crate::o::time::format_rfc3339(fetched_epoch);
        let rows = i::import(&models_dev?, &litellm?, &day)?;
        let models = i::models(&rows);
        if models.is_empty() {
            bail!("the public lists hold no model, so something else came back");
        }
        Ok(Self {
            version: VERSION,
            fetched_epoch,
            models,
        })
    }

    /// Whole or not at all: another `cai` may read it at this moment.
    fn keep(&self, state_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(state_dir)
            .and_then(|()| {
                let mut file = tempfile::NamedTempFile::new_in(state_dir)?;
                file.write_all(&serde_json::to_vec(self)?)?;
                file.persist(state_dir.join(FILE))?;
                Ok(())
            })
            .with_context(|| format!("cannot keep the price list in {}", state_dir.display()))
    }

    /// The model of this name, `maker/model`.
    pub fn model(&self, name: &str) -> Option<&Model> {
        let at = self.models.binary_search_by(|m| m.name.as_str().cmp(name));
        at.ok().map(|at| &self.models[at])
    }

    /// The model that does the work the offer is for, see [`Self::worker`].
    pub fn worker_of(&self, catalog: &Catalog, offer: &Offer) -> Option<&Model> {
        self.worker(catalog, offer.kind.as_deref(), offer.listed_as.as_deref()?)
    }

    /// The model of this name, where it makes itself what `kind` asks for. None where it calls a
    /// tool for that, such as one that makes pictures: the price of the model that calls it says
    /// nothing about them.
    fn worker(&self, catalog: &Catalog, kind: Option<&str>, name: &str) -> Option<&Model> {
        let model = self.model(name)?;
        let vocab = catalog
            .kinds_vocab
            .iter()
            .find(|k| Some(k.id.as_str()) == kind);
        let made = vocab.map_or(&[][..], |k| &k.modalities_out);
        made.iter()
            .filter(|what| MADE.contains(&what.as_str()))
            .all(|what| model.writes.contains(what))
            .then_some(model)
    }

    /// What a run cost those who pay by use, in US dollars: its tokens at the price of its model.
    pub fn cost_of(&self, catalog: &Catalog, used: &Used) -> Option<f64> {
        // A model has one public name, whichever of our accounts it ran on.
        let models = catalog.vendors.values().flat_map(|vendor| &vendor.models);
        let name = models
            .filter(|model| model.id == used.model)
            .find_map(|model| model.listed_as.as_deref())?;
        let price = self.worker(catalog, used.kind, name)?.price.as_ref()?;
        price.of_tokens(used.read, used.read_again, used.written)
    }

    /// The day of the lists, `YYYY-MM-DD`.
    pub fn day(&self) -> String {
        let mut day = crate::o::time::format_rfc3339(self.fetched_epoch);
        day.truncate(10);
        day
    }
}

/// One list, by `curl`: it is on every machine we use, and `cai` needs the network for nothing
/// else.
fn fetch_list(address: &str, file: &Path) -> Result<String> {
    let mut argv: Vec<String> = ["curl", "--fail", "--silent", "--show-error", "--location"]
        .map(String::from)
        .into();
    argv.extend(["--connect-timeout".into(), SILENT_SECS.to_string()]);
    argv.extend(["--speed-limit".into(), "1".into()]);
    argv.extend(["--speed-time".into(), SILENT_SECS.to_string()]);
    argv.extend(["--compressed".into(), "--output".into()]);
    argv.extend([file.to_string_lossy().into_owned(), address.to_owned()]);
    let ended = proc::run(&Spec {
        argv: &argv,
        cwd: None,
        // `curl` ends by itself, by the limits above.
        timeout: Duration::MAX,
        env: &[],
        env_unset: &[],
        stdin_file: None,
    })
    .with_context(|| format!("cannot fetch {address}: is curl installed?"))?;
    if ended.code != Some(0) {
        bail!("cannot fetch {address}: {}", ended.stderr.trim());
    }
    std::fs::read_to_string(file).with_context(|| format!("cannot read what {address} sent"))
}

/// One of our accounts that has a model, and under what name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Held {
    pub account: String,
    /// How the account is paid for: free, subscription, credits or metered.
    pub form: String,
    /// What `cai` calls the model there.
    pub model: String,
}

/// What we have: the accounts that can use each model, by its public name. A router is no model
/// and stands nowhere here.
pub fn ours(catalog: &Catalog) -> BTreeMap<String, Vec<Held>> {
    let mut held: BTreeMap<String, Vec<Held>> = BTreeMap::new();
    for account in catalog.accounts.values().filter(|a| a.off.is_none()) {
        let models = catalog.vendors.get(&account.vendor).map(|v| &v.models);
        for model in models.into_iter().flatten() {
            let allowed =
                account.models_allow.is_empty() || account.models_allow.contains(&model.id);
            let reached = model
                .access
                .iter()
                .any(|a| account.enabled_access.contains(a));
            if model.is_routed_maker() || !allowed || !reached {
                continue;
            }
            let name = model.listed_as.as_ref().unwrap_or(&model.id);
            held.entry(name.clone()).or_default().push(Held {
                account: account.name.clone(),
                form: account.form.to_string(),
                model: model.id.clone(),
            });
        }
    }
    held
}

/// What a model of ours that no list knows reads and makes: what the kinds of work do that our
/// profiles give it.
pub fn by_its_work(catalog: &Catalog, ours: &[Held]) -> Result<(Vec<String>, Vec<String>)> {
    let (mut reads, mut makes) = (BTreeSet::new(), BTreeSet::new());
    let kinds = catalog.kinds_vocab.iter();
    for kind in kinds.filter(|kind| catalog.kinds.contains_key(&kind.id)) {
        let offers = catalog.offers_for_profile(Some(&kind.id), None)?;
        let does = |held: &Held| {
            let mut offers = offers.iter();
            offers.any(|offer| offer.account == held.account && offer.model == held.model)
        };
        if ours.iter().any(does) {
            reads.extend(kind.modalities_in.iter().cloned());
            makes.extend(kind.modalities_out.iter().cloned());
        }
    }
    Ok((Vec::from_iter(reads), Vec::from_iter(makes)))
}

/// Who gives each model away, by the end of the model's name as [`i::tail`] makes it.
///
/// The farm names its models in prose: `openai/gpt-oss-120b, Gemini 3.8 Flash (no video)`. A name
/// without a digit, such as `auto` or `turbo`, is passed over: too many models end like that.
pub fn given_away(farm: &[Allowance]) -> BTreeMap<String, Vec<Allowance>> {
    let mut given: BTreeMap<String, Vec<Allowance>> = BTreeMap::new();
    for allowance in farm {
        let names: BTreeSet<String> = allowance
            .what
            .split([',', ';', '(', ')'])
            // `60 models including @cf/openai/gpt-oss-120b`: the last word may be the name.
            .flat_map(|part| [Some(part), part.split_whitespace().last()])
            .flatten()
            .map(i::tail)
            .filter(|name| name.len() > 3 && name.contains(|c: char| c.is_ascii_digit()))
            .collect();
        for name in names {
            given.entry(name).or_default().push(allowance.clone());
        }
    }
    given
}

/// A line for each kind of work that makes `what` for us by a tool which does not say what model
/// it uses. Without it, whoever asks for models that make pictures would think we have none.
pub fn made_by_tools(catalog: &Catalog, market: &Market, what: &str) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let kinds = catalog.kinds_vocab.iter().filter(|kind| {
        MADE.contains(&what)
            && kind.modalities_out.iter().any(|made| made == what)
            && catalog.kinds.contains_key(&kind.id)
    });
    for kind in kinds {
        let accounts: BTreeSet<String> = catalog
            .offers_for_profile(Some(&kind.id), None)?
            .into_iter()
            .filter(|offer| market.worker_of(catalog, offer).is_none())
            .map(|offer| offer.account)
            .collect();
        if !accounts.is_empty() {
            lines.push(format!(
                "Also made by {}, with a tool that does not say which model it uses: `cai offers \
                 --kind {}`.",
                Vec::from_iter(accounts).join(", "),
                kind.id
            ));
        }
    }
    Ok(lines)
}

/// A price as a person reads it: `$4 / $20` for a million tokens read and written, or
/// `$0.04 a picture`.
pub fn price_text(price: &Price) -> String {
    match price {
        Price::Tokens { read, written, .. } => format!("{} / {}", exact(read), exact(written)),
        Price::Each { amount, unit } if unit.starts_with("million") => {
            format!("{} per {unit}", exact(amount))
        }
        Price::Each { amount, unit } => format!("{} a {unit}", exact(amount)),
    }
}

fn exact(amount: &str) -> String {
    dollars(amount.parse().unwrap_or(0.0))
}

/// Cents from one dollar up, three digits that count below.
pub fn dollars(value: f64) -> String {
    let decimals = if value > 0.0 && value < 1.0 {
        (2.0 - value.log10().floor()) as usize
    } else {
        2
    };
    let text = format!("{value:.decimals$}");
    format!("${}", text.trim_end_matches('0').trim_end_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_is_short_and_keeps_the_digits_that_count() {
        let tokens = |read: &str, written: &str| {
            price_text(&Price::Tokens {
                read: read.into(),
                written: written.into(),
                read_again: None,
            })
        };
        assert_eq!(tokens("4", "20"), "$4 / $20");
        assert_eq!(tokens("0.5714", "2.2857"), "$0.571 / $2.29");
        assert_eq!(tokens("0", "100"), "$0 / $100");
        assert_eq!(tokens("0.0145", "0.1"), "$0.0145 / $0.1");
        let each = |amount: &str, unit: &str| {
            price_text(&Price::Each {
                amount: amount.into(),
                unit: unit.into(),
            })
        };
        assert_eq!(each("0.04", "picture"), "$0.04 a picture");
        assert_eq!(each("0.00002822", "second"), "$0.0000282 a second");
        assert_eq!(
            each("15", "million characters"),
            "$15 per million characters"
        );
    }

    #[test]
    fn the_models_in_the_prose_of_the_farm_are_found() {
        let farm = r#"[[allowance]]
            vendor = "V"
            url = "https://v.example"
            what = "60+ models including @cf/openai/gpt-oss-120b, Gemini 3.8 Flash (no video), auto, z/glm-5.3:free"
            limits = "10 a day"
            claim = "none"
            renewal = "daily"
            expires = ""
            trains_on_prompts = "no"
            kinds = ["text"]
            source_url = "https://v.example"
            read_on = "2026-12-20"
        "#;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), farm).unwrap();
        let given = given_away(&crate::caif::load(file.path()).unwrap());
        for name in [
            "openai/gpt-oss-120b",
            "google/gemini-3.8-flash",
            "zhipuai/glm-5.3",
        ] {
            assert!(given.contains_key(&i::tail(name)), "{name} in {given:?}");
        }
        assert!(!given.contains_key("auto") && !given.contains_key("flash"));
    }

    #[test]
    fn a_copy_of_another_version_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut market = Market {
            version: VERSION,
            fetched_epoch: 1_798_640_000,
            models: Vec::new(),
        };
        market.keep(dir.path()).unwrap();
        let kept = Market::kept(dir.path()).map(|m| m.day());
        assert_eq!(kept.as_deref(), Some("2026-12-30"));
        market.version += 1;
        market.keep(dir.path()).unwrap();
        assert!(Market::kept(dir.path()).is_none());
    }
}
