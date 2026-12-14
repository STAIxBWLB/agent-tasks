//! The bridge receives normalized busy intervals, never subjects or attendees.
use crate::{Workspace, revision, simulation::Simulation};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const OWNER: &str = "calendar-bridge-v1";
type Time = DateTime<FixedOffset>;

#[derive(Deserialize)]
struct Input {
    complete: bool,
    start: String,
    end: String,
    sources: BTreeMap<String, Vec<Page>>,
    destination: Vec<Page>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Page {
    page_token: Option<String>,
    next_page_token: Option<String>,
    items: Vec<Value>,
}

fn flatten(pages: Vec<Page>) -> Result<Vec<Value>> {
    const GAP: &str = "incomplete bridge fetch. Supply every source and destination page in order";
    ensure!(!pages.is_empty(), GAP);
    let mut seen = BTreeSet::new();
    let mut token = None;
    let mut all = Vec::new();
    for page in pages {
        ensure!(
            page.page_token == token && seen.insert(page.page_token),
            GAP
        );
        token = page.next_page_token;
        all.extend(page.items);
    }
    ensure!(token.is_none(), GAP);
    Ok(all)
}
fn event_id(source: &str, occurrence: &str) -> String {
    format!(
        "cb{}",
        revision(format!("{OWNER}:{source}:{occurrence}").as_bytes())
    )
}
fn owned(id: &str, item: &Value, allowed: &BTreeSet<String>) -> bool {
    let m = &item["extendedProperties"]["private"];
    let (Some(source), Some(occ)) = (m["bridgeSource"].as_str(), m["bridgeOccurrence"].as_str())
    else {
        return false;
    };
    m["bridgeOwner"] == OWNER
        && allowed.contains(source)
        && occ.len() == 64
        && occ
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && event_id(source, occ) == id
}
fn interval(item: &Value) -> Result<(Time, Time)> {
    let parse = |v: &Value| -> Result<Time> {
        DateTime::parse_from_rfc3339(
            v.as_str()
                .or_else(|| v["dateTime"].as_str())
                .context("missing bridge time. Supply an RFC3339 interval")?,
        )
        .context("invalid bridge time. Supply an RFC3339 interval")
    };
    let range = (parse(&item["start"])?, parse(&item["end"])?);
    ensure!(
        range.0 < range.1,
        "invalid bridge interval. Set end after start"
    );
    Ok(range)
}

impl Workspace {
    pub fn calendar_bridge(&self, requested: Option<&str>) -> Result<Value> {
        let sim = Simulation::open(self, false)?;
        let (_, destination) = sim.destination(requested)?;
        let input: Input = serde_json::from_value(sim.bridge_input()?.clone())
            .context("check bridge horizon and paginated fixture inputs")?;
        ensure!(
            input.complete,
            "incomplete bridge fetch. Supply all pages before planning"
        );
        let start = DateTime::parse_from_rfc3339(&input.start)
            .context("invalid bridge start. Supply an RFC3339 horizon")?;
        let end = DateTime::parse_from_rfc3339(&input.end)
            .context("invalid bridge end. Supply an RFC3339 horizon")?;
        ensure!(
            start < end && !input.sources.is_empty(),
            "supply a positive bridge horizon and allowed source keys"
        );
        let allowed = input.sources.keys().cloned().collect();
        let mut desired = BTreeMap::new();
        let mut existing = BTreeMap::new();
        for (source, pages) in input.sources {
            ensure!(
                !source.trim().is_empty(),
                "empty bridge source. Supply a bound source key"
            );
            for item in flatten(pages)? {
                let identity = item["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("missing stable occurrence id. Repair source pages")?;
                let range = interval(&item)?;
                if range.1 <= start || range.0 >= end {
                    continue;
                }
                let id = event_id(&source, &revision(identity.as_bytes()));
                ensure!(
                    desired.insert(id, range).is_none(),
                    "duplicate occurrence. Repair source pages"
                );
            }
        }
        for item in flatten(input.destination)? {
            let id = item["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing bridge event id. Repair destination pages")?
                .to_owned();
            ensure!(
                existing.insert(id, item).is_none(),
                "duplicate event. Repair destination pages"
            );
        }
        let mut actions = vec![];
        for (id, range) in desired {
            let action = if let Some(old) = existing.remove(&id) {
                ensure!(
                    owned(&id, &old, &allowed),
                    "foreign event ID collision. Check bridge ownership before planning"
                );
                if interval(&old)? == range {
                    continue;
                }
                "patch"
            } else {
                "insert"
            };
            actions.push(json!({"action":action,"eventId":id}));
        }
        for (id, old) in existing {
            if !owned(&id, &old, &allowed) {
                continue;
            }
            let (a, b) = interval(&old)?;
            if a >= start && b <= end {
                actions.push(json!({"action":"delete","eventId":id}));
            }
        }
        Ok(json!({"dryRun":true,"destination":destination,"actions":actions}))
    }
}
