//! Read-only lookup for `cai prompt rules`: joins declared prompt sheets from
//! `caip` with derived offers from `cai-m` without starting any model or
//! reading any quota.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Result, bail};
use caip::prompt::{PromptLimits, PromptRule, PromptSheet};
use serde::Serialize;

use crate::m::Catalog;

/// Top-level JSON document printed by `cai prompt rules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptDoc {
    pub version: u32,
    /// The kind asked for, if one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub sheets: Vec<SheetView>,
}

/// One model's prompt sheet in the `cai prompt rules` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SheetView {
    pub model: String,
    pub reader: String,
    pub offered: bool,
    pub revision: String,
    pub read: String,
    pub kinds: Vec<String>,
    pub rules: Vec<PromptRule>,
    #[serde(skip_serializing_if = "PromptLimits::is_empty")]
    pub limits: PromptLimits,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cannot: Vec<String>,
}

impl SheetView {
    fn from_sheet(model: String, sheet: &PromptSheet, offered: bool) -> Self {
        Self {
            model,
            reader: sheet.reader.clone(),
            offered,
            revision: sheet.revision.clone(),
            read: sheet.read.clone(),
            kinds: sheet.kinds.clone(),
            rules: sheet.rules.clone(),
            limits: sheet.limits.clone(),
            cannot: sheet.cannot.clone(),
        }
    }
}

/// The sheets for `kind` and `model`, each optional. `model` is the name of an offer's model or of
/// a reader, or the beginning of one. Offered sheets come first, in the order `cai` would try them.
/// Sheets without an offer follow, except when only a kind was asked for: then the question is who
/// can answer. An unknown kind or model is an error.
pub fn query(
    cat: &Catalog,
    sheets: &BTreeMap<String, PromptSheet>,
    kind: Option<&str>,
    model: Option<&str>,
) -> Result<PromptDoc> {
    if let Some(kind) = kind
        && !cat.kinds_vocab.iter().any(|k| k.id == kind)
    {
        bail!("unknown kind {kind:?}");
    }
    let named = |name: &str| model.is_none_or(|want| name.starts_with(want));
    if let Some(want) = model {
        let known = cat
            .vendors
            .values()
            .any(|v| v.models.iter().any(|m| named(&m.id)))
            || sheets
                .values()
                .any(|s| named(&s.reader) || s.answers.iter().any(|a| named(&a.model)));
        if want.is_empty() || !known {
            bail!("unknown model {want:?}");
        }
    }

    let kinds: Vec<&str> = match kind {
        Some(kind) => vec![kind],
        None => cat.kinds_vocab.iter().map(|k| k.id.as_str()).collect(),
    };
    let mut out = Vec::new();
    let mut seen: HashSet<(String, &str)> = HashSet::new();
    for kind in &kinds {
        // A known kind without a tier profile has no offers, which is not an error.
        if !cat.kinds.contains_key(*kind) {
            continue;
        }
        for offer in cat.offers_for_profile(Some(kind), None)? {
            let sheet = sheets.values().find(|s| {
                s.kinds.iter().any(|k| k == kind)
                    && s.answers
                        .iter()
                        .any(|a| a.model == offer.model && a.access == offer.access_id)
            });
            if let Some(sheet) = sheet
                && offer.runnable
                && (named(&offer.model) || named(&sheet.reader))
                && seen.insert((offer.model.clone(), sheet.reader.as_str()))
            {
                out.push(SheetView::from_sheet(offer.model, sheet, true));
            }
        }
    }

    if model.is_some() || kind.is_none() {
        for sheet in sheets.values() {
            if !sheet.kinds.iter().any(|k| kinds.contains(&k.as_str())) {
                continue;
            }
            // `model` is what an order must name: the driver's, where the reader sits behind one.
            let mut models: Vec<&str> = sheet.answers.iter().map(|a| a.model.as_str()).collect();
            if models.is_empty() {
                models.push(&sheet.reader);
            }
            for name in models {
                if (named(name) || named(&sheet.reader))
                    && seen.insert((name.to_owned(), sheet.reader.as_str()))
                {
                    out.push(SheetView::from_sheet(name.to_owned(), sheet, false));
                }
            }
        }
    }

    Ok(PromptDoc {
        version: 1,
        kind: kind.map(str::to_owned),
        sheets: out,
    })
}

/// The document as text for a person.
pub fn render(doc: &PromptDoc) -> String {
    if doc.sheets.is_empty() {
        return "no rules\n".to_owned();
    }
    let mut blocks = Vec::new();
    for s in &doc.sheets {
        let order = match (s.offered, s.model == s.reader) {
            (false, _) => "cannot be ordered now".to_owned(),
            (true, true) => "can be ordered".to_owned(),
            (true, false) => format!("can be ordered as {}", s.model),
        };
        let mut block = format!(
            "{} ({}; {order}; read {})\n",
            s.reader,
            s.kinds.join(", "),
            s.read
        );
        for rule in &s.rules {
            block.push_str(&format!("  - {}\n    {}\n", rule.text, rule.source));
        }
        if !s.cannot.is_empty() {
            block.push_str(&format!("  cannot: {}\n", s.cannot.join(", ")));
        }
        blocks.push(block);
    }
    blocks.join("\n")
}
