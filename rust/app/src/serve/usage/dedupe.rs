use super::transcripts::{self, Record, Scan};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

pub(super) fn merge_copies(
    provider: &str,
    scans: &mut [(PathBuf, Scan)],
    keep: impl Fn(&Record) -> bool,
) {
    if provider == "codex" {
        codex_shared_keys(scans);
    }
    transcripts::merge_copies(scans, provider, keep);
}

fn codex_shared_keys(scans: &mut [(PathBuf, Scan)]) {
    let mut first = HashMap::new();
    let mut shared = HashSet::new();
    for (source, (_, scan)) in scans.iter().enumerate() {
        let ends = scan
            .file_starts
            .iter()
            .skip(1)
            .copied()
            .chain([scan.records.len()]);
        for (file, (&start, end)) in scan.file_starts.iter().zip(ends).enumerate() {
            for record in &scan.records[start..end] {
                if record.session.is_empty() {
                    continue;
                }
                if *first
                    .entry(record.session.as_str())
                    .or_insert((source, file))
                    != (source, file)
                {
                    shared.insert(record.session.as_str());
                }
            }
        }
    }
    if shared.is_empty() {
        return;
    }
    let shared: HashSet<String> = shared.into_iter().map(str::to_owned).collect();
    for (_, scan) in scans {
        let ends = scan
            .file_starts
            .iter()
            .skip(1)
            .copied()
            .chain([scan.records.len()]);
        for (&start, end) in scan.file_starts.iter().zip(ends) {
            let mut occurrences = HashMap::<(String, i64, String, [u64; 5]), usize>::new();
            for record in &mut scan.records[start..end] {
                if !shared.contains(&record.session) {
                    continue;
                }
                // A moved session may have multiple identical events in each file.
                let identity = (
                    record.session.clone(),
                    record.timestamp,
                    record.model.clone(),
                    record.tokens,
                );
                let occurrence = occurrences.entry(identity).or_default();
                *occurrence += 1;
                record.key = Some(
                    serde_json::json!([
                        "codex-shared",
                        record.session,
                        record.timestamp,
                        record.model,
                        record.tokens,
                        occurrence
                    ])
                    .to_string(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(model: &str, tokens: u64, key: Option<&str>) -> Record {
        Record {
            timestamp: 1,
            session: "session".to_owned(),
            model: model.to_owned(),
            rate_model: None,
            key: key.map(str::to_owned),
            tokens: [tokens, 0, 0, 0, 0],
            one_hour: 0,
            cost: None,
            fast: false,
            ultrafast: false,
            model_calls: 0,
        }
    }

    fn scan(path: &str, records: Vec<Record>) -> (PathBuf, Scan) {
        (
            PathBuf::from(path),
            Scan {
                records,
                file_starts: vec![0],
                ..Scan::default()
            },
        )
    }

    #[test]
    fn codex_copies_match_by_occurrence_even_when_native_ids_differ() {
        let mut scans = [
            scan(
                "first",
                vec![
                    record("model", 30, Some("turn-1")),
                    record("model", 30, None),
                ],
            ),
            scan(
                "second",
                vec![
                    record("model", 30, Some("turn-2")),
                    record("model", 30, None),
                    record("model", 42, None),
                ],
            ),
        ];
        merge_copies("codex", &mut scans, |_| true);
        assert_eq!(scans[0].1.records.len(), 2);
        assert_eq!(scans[1].1.records.len(), 1);
        assert_eq!(scans[1].1.records[0].tokens[0], 42);
    }

    #[test]
    fn filtered_first_copy_does_not_claim_the_key() {
        let mut scans = [
            scan("first", vec![record("excluded", 99, Some("message"))]),
            scan("second", vec![record("included", 4, Some("message"))]),
            scan("third", vec![record("included", 10, Some("message"))]),
        ];
        merge_copies("claude", &mut scans, |record| record.model == "included");
        assert!(scans[0].1.records.is_empty());
        assert_eq!(scans[1].1.records[0].tokens[0], 10);
        assert!(scans[2].1.records.is_empty());
    }
}
