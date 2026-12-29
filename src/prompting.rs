//! Read-only lookup for `cai prompting`: joins declared prompting sheets from
//! `caip` with derived offers from `cai-m` without starting any model or
//! reading any quota.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, bail};
use caip::prompting::{PromptingLimits, PromptingRule, PromptingSheet};
use serde::Serialize;

use crate::m::Catalog;

/// Top-level JSON document emitted by `cai prompting`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptingDoc {
    pub version: u32,
    pub kind: String,
    pub sheets: Vec<SheetView>,
}

/// One model's prompting sheet in the `cai prompting` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SheetView {
    pub model: String,
    pub reader: String,
    pub offered: bool,
    pub revision: String,
    pub read: String,
    pub rules: Vec<PromptingRule>,
    #[serde(skip_serializing_if = "PromptingLimits::is_empty")]
    pub limits: PromptingLimits,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cannot: Vec<String>,
}

impl SheetView {
    fn from_sheet(model: String, sheet: &PromptingSheet, offered: bool) -> Self {
        Self {
            model,
            reader: sheet.reader.clone(),
            offered,
            revision: sheet.revision.clone(),
            read: sheet.read.clone(),
            rules: sheet.rules.clone(),
            limits: sheet.limits.clone(),
            cannot: sheet.cannot.clone(),
        }
    }
}

/// Return prompting sheets for `kind` (and optionally one offer `model` or sheet
/// `reader`). Unknown kinds and unknown models are errors.
pub fn query(
    cat: &Catalog,
    sheets: &BTreeMap<String, PromptingSheet>,
    kind: &str,
    model: Option<&str>,
) -> Result<PromptingDoc> {
    if !cat.kinds_vocab.iter().any(|k| k.id == kind) {
        bail!("unknown kind {kind:?}");
    }
    if let Some(want) = model {
        let in_vendors = cat
            .vendors
            .values()
            .any(|v| v.models.iter().any(|m| m.id == want));
        let is_reader = sheets.contains_key(want);
        let in_answers = sheets
            .values()
            .any(|s| s.answers.iter().any(|a| a.model == want));
        if !in_vendors && !is_reader && !in_answers {
            bail!("unknown model {want:?}");
        }
    }

    // Index sheets covering `kind` by the `(model, access)` offers they answer for.
    let mut by_offer: HashMap<(&str, &str), &PromptingSheet> = HashMap::new();
    for sheet in sheets.values() {
        if !sheet.kinds.iter().any(|k| k == kind) {
            continue;
        }
        for ans in &sheet.answers {
            by_offer.insert((ans.model.as_str(), ans.access.as_str()), sheet);
        }
    }

    // A known kind without a tier profile has no offers, which is not an error.
    let kind_offers = if cat.kinds.contains_key(kind) {
        cat.offers_for_profile(Some(kind), None)?
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    for offer in kind_offers.iter().filter(|o| o.runnable) {
        let Some(&sheet) = by_offer.get(&(offer.model.as_str(), offer.access_id.as_str())) else {
            continue;
        };
        if let Some(want) = model
            && offer.model != want
            && sheet.reader != want
        {
            continue;
        }
        // Keep the first runnable position when several offers share one `(model, reader)`.
        if seen.insert((offer.model.as_str(), sheet.reader.as_str())) {
            out.push(SheetView::from_sheet(offer.model.clone(), sheet, true));
        }
    }

    // With `--model`, show a matching sheet for `kind` even when no runnable offer exists.
    if let Some(want) = model
        && out.is_empty()
    {
        for sheet in sheets.values() {
            if !sheet.kinds.iter().any(|k| k == kind) {
                continue;
            }
            // `model` is what an order must name: the driver's, where the reader sits behind one.
            let mut models: Vec<&str> = sheet.answers.iter().map(|a| a.model.as_str()).collect();
            if models.is_empty() {
                models.push(&sheet.reader);
            }
            models.sort_unstable();
            models.dedup();
            for name in models {
                if name == want || sheet.reader == want {
                    out.push(SheetView::from_sheet(name.to_owned(), sheet, false));
                }
            }
        }
    }

    Ok(PromptingDoc {
        version: 1,
        kind: kind.to_owned(),
        sheets: out,
    })
}
