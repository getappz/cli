// Generated from the pinned Dembrandt type declarations; see spikes/phase1/generate-model.mjs.
use super::Presence;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value};
use std::collections::BTreeMap;

pub type Confidence = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaletteColor {
    #[serde(
        default,
        rename = "pageCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_count: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "normalized",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub normalized: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "score",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub score: Presence<Number>,
    #[serde(
        default,
        rename = "sources",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sources: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "confidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub confidence: Presence<Confidence>,
    #[serde(
        default,
        rename = "isToken",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_token: Presence<bool>,
    #[serde(
        default,
        rename = "tokens",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub tokens: Presence<Vec<String>>,
    #[serde(default, rename = "role", skip_serializing_if = "Presence::is_missing")]
    pub role: Presence<String>,
    #[serde(
        default,
        rename = "onColor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub on_color: Presence<String>,
    #[serde(
        default,
        rename = "hover",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub hover: Presence<String>,
    #[serde(
        default,
        rename = "variantOf",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub variant_of: Presence<String>,
    #[serde(default, rename = "lch", skip_serializing_if = "Presence::is_missing")]
    pub lch: Presence<String>,
    #[serde(
        default,
        rename = "oklch",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub oklch: Presence<String>,
    #[serde(
        default,
        rename = "contrastAgainst",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub contrast_against: Presence<Vec<PaletteColorContrastAgainstItem>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PaletteColorContrastAgainstItem {
    #[serde(default, rename = "bg", skip_serializing_if = "Presence::is_missing")]
    pub bg: Presence<String>,
    #[serde(
        default,
        rename = "ratio",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub ratio: Presence<Number>,
    #[serde(default, rename = "aa", skip_serializing_if = "Presence::is_missing")]
    pub aa: Presence<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CssVariable {
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(default, rename = "hex", skip_serializing_if = "Presence::is_missing")]
    pub hex: Presence<String>,
    #[serde(default, rename = "lch", skip_serializing_if = "Presence::is_missing")]
    pub lch: Presence<String>,
    #[serde(
        default,
        rename = "oklch",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub oklch: Presence<String>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SemanticEvidence {
    #[serde(
        default,
        rename = "decision",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub decision: Presence<String>,
    #[serde(default, rename = "rule", skip_serializing_if = "Presence::is_missing")]
    pub rule: Presence<String>,
    #[serde(
        default,
        rename = "reason",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub reason: Presence<String>,
    #[serde(
        default,
        rename = "tokens",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub tokens: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "alternates",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub alternates: Presence<Vec<SemanticEvidenceAlternatesItem>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SemanticEvidenceAlternatesItem {
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "sources",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sources: Presence<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DetectedColor {
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "normalized",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub normalized: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "usageFrac",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub usage_frac: Presence<Number>,
    #[serde(
        default,
        rename = "areaFrac",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub area_frac: Presence<Number>,
    #[serde(
        default,
        rename = "confidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub confidence: Presence<String>,
    #[serde(
        default,
        rename = "sources",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sources: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "isToken",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_token: Presence<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColorOccurrence {
    #[serde(default, rename = "hex", skip_serializing_if = "Presence::is_missing")]
    pub hex: Presence<String>,
    #[serde(
        default,
        rename = "paints",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub paints: Presence<String>,
    #[serde(default, rename = "slot", skip_serializing_if = "Presence::is_missing")]
    pub slot: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(default, rename = "area", skip_serializing_if = "Presence::is_missing")]
    pub area: Presence<Number>,
    #[serde(
        default,
        rename = "cssVar",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub css_var: Presence<String>,
    #[serde(
        default,
        rename = "state",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub state: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Colors {
    #[serde(
        default,
        rename = "palette",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub palette: Presence<Vec<PaletteColor>>,
    #[serde(
        default,
        rename = "semantic",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub semantic: Presence<BTreeMap<String, String>>,
    #[serde(
        default,
        rename = "semanticEvidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub semantic_evidence: Presence<BTreeMap<String, SemanticEvidence>>,
    #[serde(
        default,
        rename = "detected",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub detected: Presence<Vec<DetectedColor>>,
    #[serde(
        default,
        rename = "occurrences",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub occurrences: Presence<Vec<ColorOccurrence>>,
    #[serde(
        default,
        rename = "cssVariables",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub css_variables: Presence<BTreeMap<String, ColorsCssVariablesValue>>,
    #[serde(
        default,
        rename = "rawColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub raw_colors: Presence<Vec<PaletteColor>>,
    #[serde(default, rename = "_raw", skip_serializing_if = "Presence::is_missing")]
    pub _raw: Presence<Vec<PaletteColor>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ColorsCssVariablesValue {
    V0(String),
    V1(CssVariable),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TypographyStyle {
    #[serde(
        default,
        rename = "pageCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_count: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(
        default,
        rename = "context",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub context: Presence<String>,
    #[serde(
        default,
        rename = "family",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub family: Presence<String>,
    #[serde(
        default,
        rename = "fallbacks",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub fallbacks: Presence<LegacyFontFallbacks>,
    #[serde(default, rename = "size", skip_serializing_if = "Presence::is_missing")]
    pub size: Presence<String>,
    #[serde(
        default,
        rename = "weight",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub weight: Presence<TypographyStyleWeight>,
    #[serde(
        default,
        rename = "lineHeight",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub line_height: Presence<String>,
    #[serde(
        default,
        rename = "letterSpacing",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub letter_spacing: Presence<String>,
    #[serde(
        default,
        rename = "textTransform",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub text_transform: Presence<String>,
    #[serde(
        default,
        rename = "isVariable",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_variable: Presence<bool>,
    #[serde(
        default,
        rename = "isFluid",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_fluid: Presence<bool>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LegacyFontFallbacks {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TypographyStyleWeight {
    V0(String),
    V1(Number),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VariableFontAxis {
    #[serde(default, rename = "axis", skip_serializing_if = "Presence::is_missing")]
    pub axis: Presence<String>,
    #[serde(default, rename = "min", skip_serializing_if = "Presence::is_missing")]
    pub min: Presence<Number>,
    #[serde(default, rename = "max", skip_serializing_if = "Presence::is_missing")]
    pub max: Presence<Number>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Typography {
    #[serde(
        default,
        rename = "styles",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub styles: Presence<Vec<TypographyStyle>>,
    #[serde(
        default,
        rename = "sources",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sources: Presence<TypographySources>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TypographySources {
    #[serde(
        default,
        rename = "googleFonts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub google_fonts: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "adobeFonts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub adobe_fonts: Presence<TypographySourcesAdobeFonts>,
    #[serde(
        default,
        rename = "variableFonts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub variable_fonts: Presence<TypographySourcesAdobeFonts>,
    #[serde(
        default,
        rename = "customFonts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub custom_fonts: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "selfHostedFonts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub self_hosted_fonts: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "fontDisplay",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_display: Presence<String>,
    #[serde(
        default,
        rename = "variableAxes",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub variable_axes: Presence<Vec<VariableFontAxis>>,
    #[serde(
        default,
        rename = "openTypeFeatures",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub open_type_features: Presence<Vec<String>>,
    #[serde(default, rename = "urls", skip_serializing_if = "Presence::is_missing")]
    pub urls: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "filteredFamilies",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub filtered_families: Presence<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TypographySourcesAdobeFonts {
    V0(Vec<String>),
    V1(bool),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpacingValue {
    #[serde(
        default,
        rename = "pageCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_count: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(default, rename = "px", skip_serializing_if = "Presence::is_missing")]
    pub px: Presence<SpacingValuePx>,
    #[serde(
        default,
        rename = "display",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub display: Presence<String>,
    #[serde(default, rename = "rem", skip_serializing_if = "Presence::is_missing")]
    pub rem: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "numericValue",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub numeric_value: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SpacingValuePx {
    V0(Number),
    V1(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Spacing {
    #[serde(
        default,
        rename = "scaleType",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scale_type: Presence<String>,
    #[serde(
        default,
        rename = "commonValues",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub common_values: Presence<Vec<SpacingValue>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenValue {
    #[serde(
        default,
        rename = "pageCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_count: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "confidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub confidence: Presence<Confidence>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BorderRadius {
    #[serde(
        default,
        rename = "values",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub values: Presence<Vec<TokenValue>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BorderCombination {
    #[serde(
        default,
        rename = "pageCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_count: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(
        default,
        rename = "width",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub width: Presence<String>,
    #[serde(
        default,
        rename = "style",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub style: Presence<String>,
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "confidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub confidence: Presence<Confidence>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Borders {
    #[serde(
        default,
        rename = "widths",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub widths: Presence<Vec<TokenValue>>,
    #[serde(
        default,
        rename = "styles",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub styles: Presence<Vec<TokenValue>>,
    #[serde(
        default,
        rename = "colors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub colors: Presence<Vec<TokenValue>>,
    #[serde(
        default,
        rename = "combinations",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub combinations: Presence<Vec<BorderCombination>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Shadow {
    #[serde(
        default,
        rename = "pageCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_count: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(
        default,
        rename = "shadow",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub shadow: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "confidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub confidence: Presence<Confidence>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Gradient {
    #[serde(
        default,
        rename = "gradient",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub gradient: Presence<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Presence::is_missing")]
    pub r#type: Presence<String>,
    #[serde(
        default,
        rename = "stopColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub stop_colors: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CssState {
    #[serde(
        default,
        rename = "backgroundColor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub background_color: Presence<String>,
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "borderRadius",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub border_radius: Presence<String>,
    #[serde(
        default,
        rename = "padding",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub padding: Presence<String>,
    #[serde(
        default,
        rename = "border",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub border: Presence<String>,
    #[serde(
        default,
        rename = "boxShadow",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub box_shadow: Presence<String>,
    #[serde(
        default,
        rename = "textDecoration",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub text_decoration: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ButtonStyle {
    #[serde(
        default,
        rename = "states",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub states: Presence<ButtonStyleStates>,
    #[serde(default, rename = "text", skip_serializing_if = "Presence::is_missing")]
    pub text: Presence<String>,
    #[serde(
        default,
        rename = "fontWeight",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_weight: Presence<String>,
    #[serde(
        default,
        rename = "fontSize",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_size: Presence<String>,
    #[serde(
        default,
        rename = "classes",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub classes: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ButtonStyleStates {
    #[serde(
        default,
        rename = "default",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub default: Presence<CssState>,
    #[serde(
        default,
        rename = "hover",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub hover: Presence<CssState>,
    #[serde(
        default,
        rename = "active",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub active: Presence<CssState>,
    #[serde(
        default,
        rename = "focus",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub focus: Presence<CssState>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkStyle {
    #[serde(
        default,
        rename = "states",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub states: Presence<LinkStyleStates>,
    #[serde(
        default,
        rename = "fontWeight",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_weight: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LinkStyleStates {
    #[serde(
        default,
        rename = "default",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub default: Presence<CssState>,
    #[serde(
        default,
        rename = "hover",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub hover: Presence<CssState>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InputStyle {
    #[serde(
        default,
        rename = "specificType",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub specific_type: Presence<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Presence::is_missing")]
    pub r#type: Presence<String>,
    #[serde(
        default,
        rename = "border",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub border: Presence<String>,
    #[serde(
        default,
        rename = "borderRadius",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub border_radius: Presence<String>,
    #[serde(
        default,
        rename = "padding",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub padding: Presence<String>,
    #[serde(
        default,
        rename = "states",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub states: Presence<InputStyleStates>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InputStyleStates {
    #[serde(
        default,
        rename = "default",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub default: Presence<CssState>,
    #[serde(
        default,
        rename = "focus",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub focus: Presence<CssState>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BadgeStyle {
    #[serde(
        default,
        rename = "backgroundColor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub background_color: Presence<String>,
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "borderRadius",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub border_radius: Presence<String>,
    #[serde(
        default,
        rename = "padding",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub padding: Presence<String>,
    #[serde(
        default,
        rename = "fontSize",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_size: Presence<String>,
    #[serde(
        default,
        rename = "isRounded",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_rounded: Presence<bool>,
    #[serde(
        default,
        rename = "styleType",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub style_type: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Components {
    #[serde(
        default,
        rename = "buttons",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub buttons: Presence<Vec<ButtonStyle>>,
    #[serde(
        default,
        rename = "inputs",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub inputs: Presence<ComponentsInputs>,
    #[serde(
        default,
        rename = "links",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub links: Presence<Vec<LinkStyle>>,
    #[serde(
        default,
        rename = "badges",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub badges: Presence<ComponentsBadges>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComponentsInputs {
    V0(ComponentsInputsV0),
    V1(Vec<InputStyle>),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComponentsInputsV0 {
    #[serde(default, rename = "text", skip_serializing_if = "Presence::is_missing")]
    pub text: Presence<Vec<InputStyle>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComponentsBadges {
    V0(ComponentsBadgesV0),
    V1(Vec<BadgeStyle>),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ComponentsBadgesV0 {
    #[serde(default, rename = "all", skip_serializing_if = "Presence::is_missing")]
    pub all: Presence<Vec<BadgeStyle>>,
    #[serde(
        default,
        rename = "byVariant",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub by_variant: Presence<BTreeMap<String, Vec<BadgeStyle>>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Breakpoint {
    #[serde(default, rename = "px", skip_serializing_if = "Presence::is_missing")]
    pub px: Presence<BreakpointPx>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BreakpointPx {
    V0(Number),
    V1(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IconSystem {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Presence::is_missing")]
    pub r#type: Presence<String>,
    #[serde(
        default,
        rename = "sizes",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sizes: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "version",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub version: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type TechCategory = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Framework {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "confidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub confidence: Presence<Confidence>,
    #[serde(
        default,
        rename = "evidence",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub evidence: Presence<String>,
    #[serde(
        default,
        rename = "category",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub category: Presence<TechCategory>,
    #[serde(
        default,
        rename = "version",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub version: Presence<String>,
    #[serde(
        default,
        rename = "coverage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub coverage: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Logo {
    #[serde(
        default,
        rename = "source",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub source: Presence<String>,
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "width",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub width: Presence<Number>,
    #[serde(
        default,
        rename = "height",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub height: Presence<Number>,
    #[serde(default, rename = "alt", skip_serializing_if = "Presence::is_missing")]
    pub alt: Presence<String>,
    #[serde(
        default,
        rename = "inline",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub inline: Presence<bool>,
    #[serde(
        default,
        rename = "color",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color: Presence<String>,
    #[serde(
        default,
        rename = "ariaLabel",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub aria_label: Presence<String>,
    #[serde(
        default,
        rename = "markup",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub markup: Presence<String>,
    #[serde(
        default,
        rename = "dataUri",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub data_uri: Presence<String>,
    #[serde(
        default,
        rename = "svgColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub svg_colors: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "safeZone",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub safe_zone: Presence<LogoSafeZone>,
    #[serde(
        default,
        rename = "background",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub background: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LogoSafeZone {
    #[serde(default, rename = "top", skip_serializing_if = "Presence::is_missing")]
    pub top: Presence<Number>,
    #[serde(
        default,
        rename = "right",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub right: Presence<Number>,
    #[serde(
        default,
        rename = "bottom",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub bottom: Presence<Number>,
    #[serde(default, rename = "left", skip_serializing_if = "Presence::is_missing")]
    pub left: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Favicon {
    #[serde(default, rename = "type", skip_serializing_if = "Presence::is_missing")]
    pub r#type: Presence<String>,
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "sizes",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sizes: Presence<String>,
    #[serde(
        default,
        rename = "dataUri",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub data_uri: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WebManifest {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "shortName",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub short_name: Presence<String>,
    #[serde(
        default,
        rename = "themeColor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub theme_color: Presence<String>,
    #[serde(
        default,
        rename = "backgroundColor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub background_color: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredLink {
    #[serde(default, rename = "href", skip_serializing_if = "Presence::is_missing")]
    pub href: Presence<String>,
    #[serde(
        default,
        rename = "pathname",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pathname: Presence<String>,
    #[serde(
        default,
        rename = "locationScore",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub location_score: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MotionDuration {
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(default, rename = "ms", skip_serializing_if = "Presence::is_missing")]
    pub ms: Presence<Number>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MotionEasing {
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(default, rename = "type", skip_serializing_if = "Presence::is_missing")]
    pub r#type: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MotionAnimation {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "contexts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub contexts: Presence<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MotionContext {
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "durations",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub durations: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "easingType",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub easing_type: Presence<String>,
    #[serde(
        default,
        rename = "props",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub props: Presence<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MotionDelta {
    #[serde(default, rename = "tag", skip_serializing_if = "Presence::is_missing")]
    pub tag: Presence<String>,
    #[serde(default, rename = "text", skip_serializing_if = "Presence::is_missing")]
    pub text: Presence<String>,
    #[serde(
        default,
        rename = "pattern",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pattern: Presence<String>,
    #[serde(
        default,
        rename = "delta",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub delta: Presence<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Motion {
    #[serde(
        default,
        rename = "durations",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub durations: Presence<Vec<MotionDuration>>,
    #[serde(
        default,
        rename = "easings",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub easings: Presence<Vec<MotionEasing>>,
    #[serde(
        default,
        rename = "animations",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub animations: Presence<Vec<MotionAnimation>>,
    #[serde(
        default,
        rename = "contexts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub contexts: Presence<BTreeMap<String, MotionContext>>,
    #[serde(
        default,
        rename = "interactiveDeltas",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub interactive_deltas: Presence<Vec<MotionDelta>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WcagPair {
    #[serde(default, rename = "fg", skip_serializing_if = "Presence::is_missing")]
    pub fg: Presence<String>,
    #[serde(default, rename = "bg", skip_serializing_if = "Presence::is_missing")]
    pub bg: Presence<String>,
    #[serde(
        default,
        rename = "ratio",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub ratio: Presence<Number>,
    #[serde(default, rename = "aa", skip_serializing_if = "Presence::is_missing")]
    pub aa: Presence<bool>,
    #[serde(
        default,
        rename = "aaLarge",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub aa_large: Presence<bool>,
    #[serde(default, rename = "aaa", skip_serializing_if = "Presence::is_missing")]
    pub aaa: Presence<bool>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "state",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub state: Presence<String>,
    #[serde(default, rename = "tag", skip_serializing_if = "Presence::is_missing")]
    pub tag: Presence<String>,
    #[serde(
        default,
        rename = "source",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub source: Presence<String>,
    #[serde(
        default,
        rename = "fontSize",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_size: Presence<Number>,
    #[serde(
        default,
        rename = "fontWeight",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub font_weight: Presence<Number>,
    #[serde(
        default,
        rename = "large",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub large: Presence<bool>,
    #[serde(
        default,
        rename = "requiredAA",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub required_aa: Presence<Number>,
    #[serde(
        default,
        rename = "passAA",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pass_aa: Presence<bool>,
    #[serde(
        default,
        rename = "passAAA",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pass_aaa: Presence<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractionMeta {
    #[serde(
        default,
        rename = "snapshotId",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub snapshot_id: Presence<String>,
    #[serde(
        default,
        rename = "httpStatus",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub http_status: Presence<Number>,
    #[serde(
        default,
        rename = "designflareVersion",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub designflare_version: Presence<String>,
    #[serde(
        default,
        rename = "schemaVersion",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub schema_version: Presence<String>,
    #[serde(
        default,
        rename = "flags",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub flags: Presence<BTreeMap<String, Value>>,
    #[serde(
        default,
        rename = "viewport",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub viewport: Presence<ExtractionMetaViewport>,
    #[serde(
        default,
        rename = "context",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub context: Presence<ContextDescription>,
    #[serde(
        default,
        rename = "fontsReady",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub fonts_ready: Presence<bool>,
    #[serde(
        default,
        rename = "pendingFonts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pending_fonts: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "degraded",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub degraded: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "errors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub errors: Presence<Vec<ExtractorError>>,
    #[serde(
        default,
        rename = "requestedUrl",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub requested_url: Presence<String>,
    #[serde(
        default,
        rename = "contentLength",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub content_length: Presence<Number>,
    #[serde(
        default,
        rename = "timeouts",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub timeouts: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "crawl",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub crawl: Presence<ExtractionMetaCrawl>,
    #[serde(
        default,
        rename = "robotsWarnings",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub robots_warnings: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "sessionWarnings",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub session_warnings: Presence<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractionMetaViewport {
    #[serde(
        default,
        rename = "width",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub width: Presence<Number>,
    #[serde(
        default,
        rename = "height",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub height: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractionMetaCrawl {
    #[serde(
        default,
        rename = "technique",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub technique: Presence<String>,
    #[serde(
        default,
        rename = "pagesRequested",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pages_requested: Presence<Number>,
    #[serde(
        default,
        rename = "pagesFound",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pages_found: Presence<Number>,
    #[serde(
        default,
        rename = "pages",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pages: Presence<Vec<String>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractorError {
    #[serde(
        default,
        rename = "stage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub stage: Presence<String>,
    #[serde(
        default,
        rename = "reason",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub reason: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrandingResult {
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "extractedAt",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub extracted_at: Presence<String>,
    #[serde(default, rename = "meta", skip_serializing_if = "Presence::is_missing")]
    pub meta: Presence<ExtractionMeta>,
    #[serde(
        default,
        rename = "siteName",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub site_name: Presence<String>,
    #[serde(default, rename = "logo", skip_serializing_if = "Presence::is_missing")]
    pub logo: Presence<Logo>,
    #[serde(
        default,
        rename = "logoInstances",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub logo_instances: Presence<Vec<Logo>>,
    #[serde(
        default,
        rename = "favicons",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub favicons: Presence<Vec<Favicon>>,
    #[serde(
        default,
        rename = "manifest",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub manifest: Presence<WebManifest>,
    #[serde(
        default,
        rename = "colors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub colors: Presence<Colors>,
    #[serde(
        default,
        rename = "typography",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub typography: Presence<Typography>,
    #[serde(
        default,
        rename = "spacing",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub spacing: Presence<Spacing>,
    #[serde(
        default,
        rename = "borderRadius",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub border_radius: Presence<BorderRadius>,
    #[serde(
        default,
        rename = "borders",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub borders: Presence<Borders>,
    #[serde(
        default,
        rename = "shadows",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub shadows: Presence<Vec<Shadow>>,
    #[serde(
        default,
        rename = "gradients",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub gradients: Presence<Vec<Gradient>>,
    #[serde(
        default,
        rename = "motion",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub motion: Presence<Motion>,
    #[serde(
        default,
        rename = "components",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub components: Presence<Components>,
    #[serde(
        default,
        rename = "breakpoints",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub breakpoints: Presence<Vec<Breakpoint>>,
    #[serde(
        default,
        rename = "iconSystem",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub icon_system: Presence<Vec<IconSystem>>,
    #[serde(
        default,
        rename = "frameworks",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub frameworks: Presence<Vec<Framework>>,
    #[serde(default, rename = "wcag", skip_serializing_if = "Presence::is_missing")]
    pub wcag: Presence<Vec<WcagPair>>,
    #[serde(
        default,
        rename = "voice",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub voice: Presence<Voice>,
    #[serde(
        default,
        rename = "voiceSkipped",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub voice_skipped: Presence<VoiceSkipReason>,
    // Not in the pinned declarations; added by hand (merged multi-page voice corpus).
    #[serde(
        default,
        rename = "voiceAllPages",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub voice_all_pages: Presence<Voice>,
    #[serde(
        default,
        rename = "coverage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub coverage: Presence<CoverageSummary>,
    #[serde(
        default,
        rename = "tokenConformance",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub token_conformance: Presence<ConformanceReport>,
    #[serde(
        default,
        rename = "pages",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pages: Presence<Vec<BrandingResultPagesItem>>,
    #[serde(default, rename = "note", skip_serializing_if = "Presence::is_missing")]
    pub note: Presence<String>,
    #[serde(
        default,
        rename = "isCanvasOnly",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_canvas_only: Presence<bool>,
    #[serde(
        default,
        rename = "_discoveredLinks",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub _discovered_links: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "_extractedUrls",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub _extracted_urls: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "_pageResults",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub _page_results: Presence<Vec<BrandingResult>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BrandingResultPagesItem {
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "extractedAt",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub extracted_at: Presence<String>,
    #[serde(
        default,
        rename = "rawColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub raw_colors: Presence<Vec<PaletteColor>>,
    #[serde(
        default,
        rename = "voice",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub voice: Presence<Voice>,
    #[serde(
        default,
        rename = "voiceSkipped",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub voice_skipped: Presence<VoiceSkipReason>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default, rename = "id", skip_serializing_if = "Presence::is_missing")]
    pub id: Presence<String>,
    #[serde(
        default,
        rename = "surfaceId",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub surface_id: Presence<String>,
    #[serde(
        default,
        rename = "capturedAt",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub captured_at: Presence<String>,
    #[serde(
        default,
        rename = "payload",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub payload: Presence<BrandingResult>,
    #[serde(
        default,
        rename = "label",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub label: Presence<String>,
    #[serde(default, rename = "note", skip_serializing_if = "Presence::is_missing")]
    pub note: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type VoiceRole = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFragment {
    #[serde(default, rename = "role", skip_serializing_if = "Presence::is_missing")]
    pub role: Presence<VoiceRole>,
    #[serde(default, rename = "text", skip_serializing_if = "Presence::is_missing")]
    pub text: Presence<String>,
    #[serde(
        default,
        rename = "order",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub order: Presence<Number>,
    #[serde(
        default,
        rename = "selectorHint",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub selector_hint: Presence<String>,
    #[serde(default, rename = "page", skip_serializing_if = "Presence::is_missing")]
    pub page: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type VoicePageType = String;

pub type VoiceSkipReason = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PronounRatios {
    #[serde(
        default,
        rename = "first",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub first: Presence<Number>,
    #[serde(
        default,
        rename = "second",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub second: Presence<Number>,
    #[serde(
        default,
        rename = "third",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub third: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceStructuralMetrics {
    #[serde(
        default,
        rename = "wordCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub word_count: Presence<Number>,
    #[serde(
        default,
        rename = "sentenceCount",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sentence_count: Presence<Number>,
    #[serde(
        default,
        rename = "meanSentenceLength",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub mean_sentence_length: Presence<Number>,
    #[serde(
        default,
        rename = "sentenceLengthStdev",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub sentence_length_stdev: Presence<Number>,
    #[serde(
        default,
        rename = "exclamationRatio",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub exclamation_ratio: Presence<Number>,
    #[serde(
        default,
        rename = "questionRatio",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub question_ratio: Presence<Number>,
    #[serde(
        default,
        rename = "longWordRatio",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub long_word_ratio: Presence<Number>,
    #[serde(
        default,
        rename = "avgSyllablesPerWord",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub avg_syllables_per_word: Presence<Number>,
    #[serde(
        default,
        rename = "lowSample",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub low_sample: Presence<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceLexicalMetrics {
    #[serde(
        default,
        rename = "personPronounRatio",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub person_pronoun_ratio: Presence<PronounRatios>,
    #[serde(
        default,
        rename = "readability",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub readability: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceMetrics {
    #[serde(
        default,
        rename = "structural",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub structural: Presence<VoiceStructuralMetrics>,
    #[serde(
        default,
        rename = "lexical",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub lexical: Presence<VoiceLexicalMetrics>,
    #[serde(default, rename = "lang", skip_serializing_if = "Presence::is_missing")]
    pub lang: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Voice {
    #[serde(
        default,
        rename = "fragments",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub fragments: Presence<Vec<VoiceFragment>>,
    #[serde(
        default,
        rename = "metrics",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub metrics: Presence<VoiceMetrics>,
    #[serde(
        default,
        rename = "pageType",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_type: Presence<VoicePageType>,
    #[serde(
        default,
        rename = "belowWordFloor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub below_word_floor: Presence<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptions {
    #[serde(default, rename = "slow", skip_serializing_if = "Presence::is_missing")]
    pub slow: Presence<bool>,
    #[serde(
        default,
        rename = "darkMode",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub dark_mode: Presence<bool>,
    #[serde(
        default,
        rename = "mobile",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub mobile: Presence<bool>,
    #[serde(
        default,
        rename = "reveal",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub reveal: Presence<bool>,
    #[serde(
        default,
        rename = "stealth",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub stealth: Presence<bool>,
    #[serde(default, rename = "wcag", skip_serializing_if = "Presence::is_missing")]
    pub wcag: Presence<bool>,
    #[serde(
        default,
        rename = "voice",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub voice: Presence<bool>,
    #[serde(
        default,
        rename = "keepAnimations",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub keep_animations: Presence<bool>,
    #[serde(
        default,
        rename = "verbose",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub verbose: Presence<bool>,
    #[serde(
        default,
        rename = "navigationTimeout",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub navigation_timeout: Presence<Number>,
    #[serde(
        default,
        rename = "screenshotPath",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub screenshot_path: Presence<String>,
    #[serde(
        default,
        rename = "discoverLinks",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub discover_links: Presence<Number>,
    #[serde(
        default,
        rename = "includeRawColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub include_raw_colors: Presence<bool>,
    #[serde(
        default,
        rename = "userAgent",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub user_agent: Presence<String>,
    #[serde(
        default,
        rename = "locale",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub locale: Presence<String>,
    #[serde(
        default,
        rename = "timezoneId",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub timezone_id: Presence<String>,
    #[serde(
        default,
        rename = "acceptLanguage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub accept_language: Presence<String>,
    #[serde(
        default,
        rename = "screenSize",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub screen_size: Presence<String>,
    #[serde(
        default,
        rename = "cookie",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub cookie: Presence<String>,
    #[serde(
        default,
        rename = "cookieFile",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub cookie_file: Presence<String>,
    #[serde(
        default,
        rename = "basicAuth",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub basic_auth: Presence<String>,
    #[serde(
        default,
        rename = "login",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub login: Presence<bool>,
    #[serde(
        default,
        rename = "saveStorageState",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub save_storage_state: Presence<String>,
    #[serde(
        default,
        rename = "httpCredentials",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub http_credentials: Presence<ExtractOptionsHttpCredentials>,
    #[serde(
        default,
        rename = "storageState",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub storage_state: Presence<ExtractOptionsStorageState>,
    #[serde(
        default,
        rename = "sessionCookies",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub session_cookies: Presence<Vec<ExtractOptionsSessionCookiesItem>>,
    #[serde(
        default,
        rename = "header",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub header: Presence<ExtractOptionsHeader>,
    #[serde(
        default,
        rename = "teach",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub teach: Presence<bool>,
    #[serde(
        default,
        rename = "_version",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub _version: Presence<String>,
    #[serde(
        default,
        rename = "browser",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub browser: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptionsHttpCredentials {
    #[serde(
        default,
        rename = "username",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub username: Presence<String>,
    #[serde(
        default,
        rename = "password",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub password: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptionsStorageState {
    #[serde(
        default,
        rename = "cookies",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub cookies: Presence<Vec<ExtractOptionsStorageStateCookiesItem>>,
    #[serde(
        default,
        rename = "origins",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub origins: Presence<Vec<ExtractOptionsStorageStateOriginsItem>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptionsStorageStateCookiesItem {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "domain",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub domain: Presence<String>,
    #[serde(default, rename = "path", skip_serializing_if = "Presence::is_missing")]
    pub path: Presence<String>,
    #[serde(
        default,
        rename = "expires",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub expires: Presence<Number>,
    #[serde(
        default,
        rename = "httpOnly",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub http_only: Presence<bool>,
    #[serde(
        default,
        rename = "secure",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub secure: Presence<bool>,
    #[serde(
        default,
        rename = "sameSite",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub same_site: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptionsStorageStateOriginsItem {
    #[serde(
        default,
        rename = "origin",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub origin: Presence<String>,
    #[serde(
        default,
        rename = "localStorage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub local_storage: Presence<Vec<ExtractOptionsStorageStateOriginsItemLocalStorageItem>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptionsStorageStateOriginsItemLocalStorageItem {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractOptionsSessionCookiesItem {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "domain",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub domain: Presence<String>,
    #[serde(default, rename = "path", skip_serializing_if = "Presence::is_missing")]
    pub path: Presence<String>,
    #[serde(
        default,
        rename = "expires",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub expires: Presence<Number>,
    #[serde(
        default,
        rename = "httpOnly",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub http_only: Presence<bool>,
    #[serde(
        default,
        rename = "secure",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub secure: Presence<bool>,
    #[serde(
        default,
        rename = "sameSite",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub same_site: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExtractOptionsHeader {
    V0(String),
    V1(Vec<String>),
}

pub type TokenScope = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageEntry {
    #[serde(
        default,
        rename = "family",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub family: Presence<String>,
    #[serde(
        default,
        rename = "token",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub token: Presence<String>,
    #[serde(
        default,
        rename = "pages",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub pages: Presence<Number>,
    #[serde(
        default,
        rename = "coverage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub coverage: Presence<Number>,
    #[serde(
        default,
        rename = "scope",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub scope: Presence<TokenScope>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageFamily {
    #[serde(
        default,
        rename = "tokens",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub tokens: Presence<Number>,
    #[serde(
        default,
        rename = "meanCoverage",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub mean_coverage: Presence<Number>,
    #[serde(
        default,
        rename = "pageLocal",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub page_local: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CoverageSummary {
    #[serde(
        default,
        rename = "totalPages",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub total_pages: Presence<Number>,
    #[serde(
        default,
        rename = "score",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub score: Presence<Number>,
    #[serde(
        default,
        rename = "byFamily",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub by_family: Presence<BTreeMap<String, CoverageFamily>>,
    #[serde(
        default,
        rename = "outliers",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub outliers: Presence<Vec<CoverageEntry>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type TokenKind = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesignToken {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(default, rename = "kind", skip_serializing_if = "Presence::is_missing")]
    pub kind: Presence<TokenKind>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<DesignTokenValue>,
    #[serde(
        default,
        rename = "source",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub source: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DesignTokenValue {
    V0(String),
    V1(Number),
}

pub type ConformanceCategory = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OffTokenValue {
    #[serde(
        default,
        rename = "category",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub category: Presence<ConformanceCategory>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(
        default,
        rename = "nearest",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub nearest: Presence<OffTokenValueNearest>,
    #[serde(
        default,
        rename = "distance",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub distance: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OffTokenValueNearest {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CategoryConformance {
    #[serde(
        default,
        rename = "checked",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub checked: Presence<Number>,
    #[serde(
        default,
        rename = "offToken",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub off_token: Presence<Number>,
    #[serde(
        default,
        rename = "tokens",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub tokens: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConformanceReport {
    #[serde(
        default,
        rename = "checkedAt",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub checked_at: Presence<String>,
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(
        default,
        rename = "commit",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub commit: Presence<String>,
    #[serde(
        default,
        rename = "tokenSources",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub token_sources: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "tokens",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub tokens: Presence<BTreeMap<String, Number>>,
    #[serde(
        default,
        rename = "categories",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub categories: Presence<BTreeMap<String, CategoryConformance>>,
    #[serde(
        default,
        rename = "offToken",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub off_token: Presence<Vec<OffTokenValue>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type Json = Value;

pub type JsonObject = BTreeMap<String, Value>;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RawToken {
    #[serde(default, rename = "path", skip_serializing_if = "Presence::is_missing")]
    pub path: Presence<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Presence::is_missing")]
    pub r#type: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<Json>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Rendered {
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(
        default,
        rename = "count",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub count: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConformanceOptions {
    #[serde(
        default,
        rename = "colorDeltaE",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color_delta_e: Presence<Number>,
    #[serde(
        default,
        rename = "checkedAt",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub checked_at: Presence<String>,
    #[serde(
        default,
        rename = "commit",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub commit: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParsedCookie {
    #[serde(default, rename = "name", skip_serializing_if = "Presence::is_missing")]
    pub name: Presence<String>,
    #[serde(
        default,
        rename = "value",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub value: Presence<String>,
    #[serde(default, rename = "url", skip_serializing_if = "Presence::is_missing")]
    pub url: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScreenSize {
    #[serde(
        default,
        rename = "width",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub width: Presence<Number>,
    #[serde(
        default,
        rename = "height",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub height: Presence<Number>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type ColorScheme = String;

pub type ReducedMotion = String;

pub type ForcedColors = String;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextDescription {
    #[serde(
        default,
        rename = "viewport",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub viewport: Presence<ScreenSize>,
    #[serde(
        default,
        rename = "deviceScaleFactor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub device_scale_factor: Presence<Number>,
    #[serde(
        default,
        rename = "isMobile",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_mobile: Presence<bool>,
    #[serde(
        default,
        rename = "hasTouch",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub has_touch: Presence<bool>,
    #[serde(
        default,
        rename = "colorScheme",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color_scheme: Presence<ColorScheme>,
    #[serde(
        default,
        rename = "reducedMotion",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub reduced_motion: Presence<ReducedMotion>,
    #[serde(
        default,
        rename = "forcedColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub forced_colors: Presence<ForcedColors>,
    #[serde(
        default,
        rename = "locale",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub locale: Presence<String>,
    #[serde(
        default,
        rename = "timezoneId",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub timezone_id: Presence<String>,
    #[serde(
        default,
        rename = "userAgent",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub user_agent: Presence<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextOptions {
    #[serde(
        default,
        rename = "viewport",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub viewport: Presence<ScreenSize>,
    #[serde(
        default,
        rename = "screen",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub screen: Presence<ScreenSize>,
    #[serde(
        default,
        rename = "userAgent",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub user_agent: Presence<String>,
    #[serde(
        default,
        rename = "locale",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub locale: Presence<String>,
    #[serde(
        default,
        rename = "timezoneId",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub timezone_id: Presence<String>,
    #[serde(
        default,
        rename = "extraHTTPHeaders",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub extra_httpheaders: Presence<BTreeMap<String, String>>,
    #[serde(
        default,
        rename = "deviceScaleFactor",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub device_scale_factor: Presence<Number>,
    #[serde(
        default,
        rename = "isMobile",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub is_mobile: Presence<bool>,
    #[serde(
        default,
        rename = "hasTouch",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub has_touch: Presence<bool>,
    #[serde(
        default,
        rename = "colorScheme",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub color_scheme: Presence<ColorScheme>,
    #[serde(
        default,
        rename = "reducedMotion",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub reduced_motion: Presence<ReducedMotion>,
    #[serde(
        default,
        rename = "forcedColors",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub forced_colors: Presence<ForcedColors>,
    #[serde(
        default,
        rename = "permissions",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub permissions: Presence<Vec<String>>,
    #[serde(
        default,
        rename = "httpCredentials",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub http_credentials: Presence<ExtractOptionsHttpCredentials>,
    #[serde(
        default,
        rename = "storageState",
        skip_serializing_if = "Presence::is_missing"
    )]
    pub storage_state: Presence<ExtractOptionsStorageState>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}
