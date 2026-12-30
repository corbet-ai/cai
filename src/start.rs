//! What an offer needs to be started on this machine, looked at in one place.
//!
//! The declarations say which offers exist. Whether one of them can be started *here* depends on
//! the machine: is there a card with a launch for the model, is its launcher installed, does the
//! cage know the harness. `cai job`, `cai job climb` and `cai test run` ask this before an offer is chosen,
//! so one that cannot start is passed over with its reason, and `cai offers` shows the same
//! answer. Found out only at the start, every such offer first took a slot and a reading of its
//! quota, and a cage that refused it left a failed attempt that counted against the model.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use cai_m::{BillingForm, Offer, Order, PriceLimit};
use caih::proc::{self, Spec};
use caih::{CardLaunch, HarnessCard};

use crate::run::pick_launch_for_order;

/// How long a cage may take to say which harnesses it knows. It only lists a folder; the time is
/// for a machine under load.
const LIST_SECS: u64 = 20;

/// What a gate is started as (`caib` runs `sh -c <command>`), and so the name of its settings in
/// the cage.
const GATE_SHELL: &str = "sh";

/// The longest reason taken over from a cage.
const REASON_CHARS: usize = 300;

/// Everything on this machine that decides whether an offer can be started.
pub struct Starter<'c> {
    cards: &'c [HarnessCard],
    launcher_dirs: &'c BTreeMap<String, PathBuf>,
    cage: Option<&'c Path>,
    /// The harnesses the cage has settings for, asked when the first offer comes to it: an order
    /// refused earlier starts nothing, not even the cage. `None` inside means that the cage does
    /// not answer the question; then it speaks against nobody, and says so at the start.
    caged: OnceCell<Option<BTreeSet<String>>>,
}

/// What starts one offer.
#[derive(Debug)]
pub struct Start<'c> {
    pub card: &'c HarnessCard,
    pub launch: &'c CardLaunch,
    /// The launcher the card names, as it was found on this machine.
    pub launcher: PathBuf,
}

impl<'c> Starter<'c> {
    pub fn new(
        cards: &'c [HarnessCard],
        launcher_dirs: &'c BTreeMap<String, PathBuf>,
        cage: Option<&'c Path>,
    ) -> Self {
        Self {
            cards,
            launcher_dirs,
            cage,
            caged: OnceCell::new(),
        }
    }

    /// What starts `offer` for `order`, or why nothing does.
    pub fn for_order(&self, offer: &Offer, order: &Order) -> Result<Start<'c>, String> {
        // A review-only harness never builds. Not a refused slot: waiting would not change it.
        if order.not_maker.is_none() && self.card(offer).is_some_and(|card| card.review_only) {
            return Err("its harness only reviews, and this order names no maker to review".into());
        }
        // The matcher looks at the price too. This is the last look before something runs, and
        // the only one that does not depend on what the matcher was asked.
        if matches!(order.price_limit, PriceLimit::NothingExtra)
            && !matches!(offer.form, BillingForm::Free | BillingForm::Subscription)
        {
            return Err(format!("it costs extra ({})", offer.form.as_str()));
        }
        let excluded: Vec<&str> = order
            .not_maker
            .iter()
            .chain(&order.exclude_makers)
            .map(String::as_str)
            .collect();
        self.here(offer, &excluded)
    }

    /// What starts `offer` on this machine, whatever the order; none of the makers `excluded`.
    pub fn here(&self, offer: &Offer, excluded: &[&str]) -> Result<Start<'c>, String> {
        // Workers start only from a harness card: without one, or without a launch for the
        // model, the offer is refused; the vendor's own command is never run.
        let card = self
            .card(offer)
            .ok_or_else(|| format!("there is no card for its harness {:?}", offer.harness))?;
        let launch = pick_launch_for_order(card, offer, excluded).ok_or_else(|| {
            let what = if excluded.is_empty() {
                "has no launch for this model"
            } else {
                "has no launch for this model that names a maker the order allows"
            };
            format!("the card of {} {what}", card.harness)
        })?;
        if self.cage.is_none() && (launch.confinement.is_some() || launch.sandbox_profile.is_some())
        {
            return Err("it runs only in a cage, and there is none".into());
        }
        if self.cage.is_some() && launch.remote.is_some() {
            return Err("it runs on another machine, where the cage does not reach".into());
        }
        // A card names its launcher by name only: the local folders first, then PATH.
        let name = caih::card_launcher(card);
        let launcher = caih::resolve_launcher(&name, self.launcher_dirs, None)
            .ok_or_else(|| format!("its launcher {name} is not installed"))?;
        if let Some(known) = self.caged()
            && !known.contains(&name)
        {
            return Err(format!("the cage has no settings for {name}"));
        }
        Ok(Start {
            card,
            launch,
            launcher,
        })
    }

    /// Whether a gate can run: the caller's shell command over what the harness wrote. That is
    /// code of the model, so with a cage it goes into the cage too.
    pub fn gate(&self) -> Result<(), String> {
        match self.caged() {
            Some(known) if !known.contains(GATE_SHELL) => Err(format!(
                "a gate runs what the harness wrote, so it goes into the cage too, and the cage \
                 has no settings for {GATE_SHELL}"
            )),
            _ => Ok(()),
        }
    }

    fn card(&self, offer: &Offer) -> Option<&'c HarnessCard> {
        self.cards.iter().find(|c| c.harness == offer.harness)
    }

    fn caged(&self) -> Option<&BTreeSet<String>> {
        let cage = self.cage?;
        self.caged.get_or_init(|| ask(cage)).as_ref()
    }
}

/// The harnesses `cage --list` names. The question is a part of `caih`'s cage that others may
/// not have, so an error or an empty answer means "not known" and never "none".
fn ask(cage: &Path) -> Option<BTreeSet<String>> {
    let argv = [cage.to_string_lossy().into_owned(), "--list".to_owned()];
    let said = proc::run(&Spec {
        argv: &argv,
        cwd: None,
        timeout: Duration::from_secs(LIST_SECS),
        env: &[],
        env_unset: &[],
        stdin_file: None,
    })
    .ok()
    .filter(proc::Outcome::success)?;
    let names: BTreeSet<String> = said
        .stdout
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    (!names.is_empty()).then_some(names)
}

/// The place where a cage writes why it started nothing (`CAGE_REFUSAL`).
///
/// Its exit code cannot say it: 125 is also what a harness may end with. The file lies outside
/// the working folder, where no harness in the cage can reach it, so what stands there comes
/// from the cage.
pub(crate) struct Refusal {
    dir: tempfile::TempDir,
}

impl Refusal {
    pub(crate) fn new() -> Result<Self> {
        let dir = tempfile::tempdir().context("a folder for what the cage says")?;
        Ok(Self { dir })
    }

    fn file(&self) -> PathBuf {
        self.dir.path().join("refusal")
    }

    /// The variable the cage is told the place by.
    pub(crate) fn env(&self) -> (String, String) {
        let file = self.file().to_string_lossy().into_owned();
        ("CAGE_REFUSAL".to_owned(), file)
    }

    /// Why nothing was started, on one line; `None` when the harness was.
    pub(crate) fn read(&self) -> Option<String> {
        let said = std::fs::read(self.file()).ok()?;
        let said = String::from_utf8_lossy(&said);
        let line = said.split_whitespace().collect::<Vec<_>>().join(" ");
        (!line.is_empty()).then(|| line.chars().take(REASON_CHARS).collect())
    }
}

/// The cage a command was given: a program, or none because the caller said so in words. Asked
/// for by the commands that hand a harness over to a folder of the caller's.
pub fn cage_choice(cage: Option<PathBuf>, no_cage: bool) -> Result<Option<PathBuf>> {
    match (cage, no_cage) {
        // CAI_CAGE may stand in the environment of the whole account; the flag is about this run.
        (_, true) => Ok(None),
        (Some(cage), false) => {
            check_cage(&cage)?;
            Ok(Some(cage))
        }
        (None, false) => bail!(
            "a harness gets every right of this account unless a cage holds it: name one with \
             --cage PROGRAM (or CAI_CAGE), or say --no-cage"
        ),
    }
}

/// A cage is named by an absolute path to a program.
pub fn check_cage(cage: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let is_program =
        std::fs::metadata(cage).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if !cage.is_absolute() || !is_program {
        bail!(
            "--cage must be an absolute path to an executable file: {}",
            cage.display()
        );
    }
    Ok(())
}
