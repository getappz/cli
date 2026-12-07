//! Conformance Markdown (port of `lib/formatters/conformance-md.ts`).
//!
//! A wiki page for one run: counts per category, then the off-token values with their nearest
//! token. Plain Markdown tables only, so it renders anywhere. Consumes an existing report; it
//! runs no check and touches no browser.
use designflare_tokens::conformance::{
    CategoryConformance, ConformanceCategory, ConformanceReport, OffTokenValue,
};
use designflare_tokens::drift::js_num;

/// Renderer options (the reference's `{ version, maxOffToken }`).
#[derive(Debug, Clone, Default)]
pub struct ConformanceMdOptions {
    pub version: Option<String>,
    pub max_off_token: Option<usize>,
}

fn label(category: ConformanceCategory) -> &'static str {
    match category {
        ConformanceCategory::Color => "Colour",
        ConformanceCategory::Radius => "Radius",
        ConformanceCategory::FontSize => "Font size",
    }
}

/// One line: line breaks collapsed so a value cannot start a new block.
fn line(s: &str) -> String {
    s.replace(['\r', '\n', '\u{2028}', '\u{2029}'], " ")
}

/// A table cell: pipes escaped, and backticks swapped so a value cannot end its code span.
fn cell(s: &str) -> String {
    line(s).replace('|', "\\|").replace('`', "'")
}

fn distance_label(row: &OffTokenValue) -> String {
    match row.distance {
        None => String::new(),
        Some(d) if row.category == ConformanceCategory::Color => format!("ΔE {}", js_num(d)),
        Some(d) => format!("{}px", js_num(d)),
    }
}

pub fn generate_conformance_md(
    report: &ConformanceReport,
    options: &ConformanceMdOptions,
) -> String {
    let total = report.off_token.len();
    let noun = format!(
        "{total} off-token value{}",
        if total == 1 { "" } else { "s" }
    );
    let verdict = match options.max_off_token {
        None => noun,
        Some(max) => format!(
            "{noun}, {} the limit of {max}",
            if total > max { "above" } else { "within" }
        ),
    };

    let commit = report
        .commit
        .as_deref()
        .filter(|c| !c.is_empty())
        .map(|c| format!(" · {}", line(&c.chars().take(12).collect::<String>())))
        .unwrap_or_default();
    let version = options
        .version
        .as_deref()
        .filter(|v| !v.is_empty())
        .map(|v| format!(" · designflare {}", line(v)))
        .unwrap_or_default();
    let dimension = if report.tokens.dimension > 0 {
        format!(
            ", {} unnamed dimensions standing in where a kind has none",
            report.tokens.dimension
        )
    } else {
        String::new()
    };

    let c = &report.categories;
    let row = |category: ConformanceCategory, counts: CategoryConformance| {
        let tokens = if counts.tokens == 0 {
            "none of this type".to_string()
        } else {
            counts.tokens.to_string()
        };
        format!(
            "| {} | {tokens} | {} | {} |",
            label(category),
            counts.checked,
            counts.off_token
        )
    };

    let mut lines = vec![
        "# Rendered values against tokens".to_string(),
        String::new(),
        format!(
            "{} · {}{commit}{version}",
            line(&report.url),
            line(&report.checked_at)
        ),
        String::new(),
        format!(
            "**{verdict}.** Tokens read from {}: {} colours, {} radii, {} font sizes{dimension}.",
            line(&report.token_sources.join(", ")),
            report.tokens.color,
            report.tokens.radius,
            report.tokens.font_size
        ),
        String::new(),
        "| Category | Tokens | Rendered values | Off token |".to_string(),
        "|---|---|---|---|".to_string(),
        row(ConformanceCategory::Color, c.color),
        row(ConformanceCategory::Radius, c.radius),
        row(ConformanceCategory::FontSize, c.font_size),
        String::new(),
    ];

    if total > 0 {
        lines.extend([
            "## Off-token values".to_string(),
            String::new(),
            "| Category | Rendered | Seen | Nearest token | Distance |".to_string(),
            "|---|---|---|---|---|".to_string(),
        ]);
        lines.extend(report.off_token.iter().map(|r| {
            let nearest = r.nearest.as_ref().map_or_else(
                || "none".to_string(),
                |n| format!("`{}` ({})", cell(&n.name), cell(&n.value)),
            );
            format!(
                "| {} | `{}` | {} | {nearest} | {} |",
                label(r.category),
                cell(&r.value),
                js_num(r.count),
                distance_label(r)
            )
        }));
        lines.push(String::new());
    }
    lines.join("\n")
}
