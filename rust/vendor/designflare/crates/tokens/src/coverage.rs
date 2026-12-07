//! Multi-page coverage scoring ported from Dembrandt `lib/coverage.ts`.
use designflare_model::model::{CoverageEntry, CoverageFamily, CoverageSummary, Presence};
use serde_json::Number;
use std::collections::BTreeMap;

pub const OUTLIERS_PER_FAMILY: usize = 5;
const FAMILY_ORDER: [&str; 6] = [
    "color",
    "typography",
    "spacing",
    "radius",
    "border",
    "shadow",
];

fn family_rank(family: &str) -> usize {
    FAMILY_ORDER
        .iter()
        .position(|known| *known == family)
        .unwrap_or(FAMILY_ORDER.len())
}

fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn number(value: f64) -> Presence<Number> {
    if value.fract() == 0.0 && value >= 0.0 && value <= u64::MAX as f64 {
        Presence::Value(Number::from(value as u64))
    } else {
        Number::from_f64(value)
            .map(Presence::Value)
            .unwrap_or(Presence::Null)
    }
}

pub fn scope_of(pages: u64, total_pages: u64) -> String {
    if total_pages <= 1 || pages >= total_pages {
        "site".into()
    } else if pages <= 1 {
        "page".into()
    } else {
        "section".into()
    }
}

pub fn coverage_entry(family: &str, token: &str, pages: u64, total_pages: u64) -> CoverageEntry {
    let bounded = pages.min(total_pages);
    CoverageEntry {
        family: Presence::Value(family.into()),
        token: Presence::Value(token.into()),
        pages: number(bounded as f64),
        coverage: number(if total_pages > 0 {
            round(bounded as f64 / total_pages as f64)
        } else {
            0.0
        }),
        scope: Presence::Value(scope_of(bounded, total_pages)),
        ..Default::default()
    }
}

pub fn summarize_coverage(entries: &[CoverageEntry], total_pages: u64) -> Option<CoverageSummary> {
    if total_pages <= 1 || entries.is_empty() {
        return None;
    }
    let mut by_family: BTreeMap<String, CoverageFamily> = BTreeMap::new();
    for entry in entries {
        let family = entry
            .family
            .as_ref()
            .map(String::as_str)
            .unwrap_or_default()
            .to_string();
        let coverage = entry
            .coverage
            .as_ref()
            .and_then(Number::as_f64)
            .unwrap_or(0.0);
        let row = by_family.entry(family).or_default();
        let tokens = row.tokens.as_ref().and_then(Number::as_u64).unwrap_or(0) + 1;
        row.tokens = number(tokens as f64);
        let mean = row
            .mean_coverage
            .as_ref()
            .and_then(Number::as_f64)
            .unwrap_or(0.0)
            + coverage;
        row.mean_coverage = number(mean);
        if entry.scope.as_ref().is_some_and(|scope| scope == "page") {
            let local = row
                .page_local
                .as_ref()
                .and_then(Number::as_u64)
                .unwrap_or(0)
                + 1;
            row.page_local = number(local as f64);
        }
    }
    for family in by_family.values_mut() {
        let tokens = family.tokens.as_ref().and_then(Number::as_u64).unwrap_or(0);
        let mean = family
            .mean_coverage
            .as_ref()
            .and_then(Number::as_f64)
            .unwrap_or(0.0);
        family.mean_coverage = number(if tokens > 0 {
            round(mean / tokens as f64)
        } else {
            0.0
        });
    }
    let score = if by_family.is_empty() {
        0
    } else {
        let total: f64 = by_family
            .values()
            .filter_map(|family| family.mean_coverage.as_ref())
            .filter_map(Number::as_f64)
            .sum();
        (total / by_family.len() as f64 * 100.0).round() as u64
    };
    let mut outliers: Vec<CoverageEntry> = entries
        .iter()
        .filter(|entry| entry.scope.as_ref().is_some_and(|scope| scope == "page"))
        .cloned()
        .collect();
    outliers.sort_by(|a, b| {
        let af = a.family.as_ref().map(String::as_str).unwrap_or_default();
        let bf = b.family.as_ref().map(String::as_str).unwrap_or_default();
        family_rank(af)
            .cmp(&family_rank(bf))
            .then_with(|| af.cmp(bf))
            .then_with(|| {
                a.token
                    .as_ref()
                    .map(String::as_str)
                    .unwrap_or_default()
                    .cmp(b.token.as_ref().map(String::as_str).unwrap_or_default())
            })
    });
    let mut per_family: BTreeMap<String, usize> = BTreeMap::new();
    outliers.retain(|entry| {
        let family = entry
            .family
            .as_ref()
            .map(String::as_str)
            .unwrap_or_default()
            .to_string();
        let count = per_family.entry(family).or_default();
        *count += 1;
        *count <= OUTLIERS_PER_FAMILY
    });
    Some(CoverageSummary {
        total_pages: number(total_pages as f64),
        score: number(score as f64),
        by_family: Presence::Value(by_family),
        outliers: Presence::Value(outliers),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_follows_page_presence() {
        assert_eq!(scope_of(5, 5), "site");
        assert_eq!(scope_of(1, 5), "page");
        assert_eq!(scope_of(3, 5), "section");
        assert_eq!(scope_of(5, 1), "site");
    }

    #[test]
    fn coverage_bounds_and_rounds() {
        let entry = coverage_entry("color", "#fff", 7, 5);
        assert_eq!(entry.pages.as_ref().unwrap().as_u64(), Some(5));
        assert_eq!(entry.coverage.as_ref().unwrap().as_f64(), Some(1.0));
        assert_eq!(entry.scope.as_ref().unwrap(), "site");
        let entry = coverage_entry("color", "#fff", 1, 3);
        assert_eq!(entry.coverage.as_ref().unwrap().as_f64(), Some(0.333));
    }

    #[test]
    fn summary_weights_families_equally_and_caps_outliers() {
        let mut entries = vec![
            coverage_entry("color", "#a", 2, 2),
            coverage_entry("radius", "4px", 2, 2),
        ];
        for index in 0..8 {
            entries.push(coverage_entry("border", &format!("{index}px"), 1, 2));
        }
        let summary = summarize_coverage(&entries, 2).unwrap();
        assert_eq!(summary.total_pages.as_ref().unwrap().as_u64(), Some(2));
        assert_eq!(summary.score.as_ref().unwrap().as_u64(), Some(83));
        assert_eq!(summary.outliers.as_ref().unwrap().len(), 5);
        assert_eq!(
            summary
                .by_family
                .as_ref()
                .unwrap()
                .get("border")
                .unwrap()
                .page_local
                .as_ref()
                .unwrap()
                .as_u64(),
            Some(8)
        );
    }

    #[test]
    fn single_page_has_no_summary() {
        assert!(summarize_coverage(&[coverage_entry("color", "#a", 1, 1)], 1).is_none());
        assert!(summarize_coverage(&[], 2).is_none());
    }
}
