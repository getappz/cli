//! Import an existing DesignFlare export into a project.
use designflare_format::{dtcg_validate::validate_tokens_object, markdown};
use designflare_tokens::dtcg::to_dtcg_tokens;
use serde_json::{Value, json};
use std::{fs, io::Write, path::Path};

const MAX_EXPORT: u64 = 4 * 1024 * 1024;
const DESIGN_FILE: &str = "DESIGN.md";
const TOKENS_FILE: &str = "design.tokens.json";

pub(crate) fn import(workspace: &Path, source_file: &str) -> Result<Value, String> {
    let workspace = workspace
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let input = crate::design::read_file(&workspace, source_file, MAX_EXPORT)?;
    let export: Value =
        serde_json::from_str(&input).map_err(|_| "Invalid DesignFlare JSON export.")?;
    let tokens = to_dtcg_tokens(&export);
    let validation = validate_tokens_object(&tokens);
    if !validation.valid {
        return Err("The DesignFlare export produced invalid design tokens.".into());
    }
    if validation.token_count.unwrap_or(0) == 0 {
        return Err("The DesignFlare export contains no supported design tokens.".into());
    }
    let design = markdown::generate_design_md_value(&export, &Default::default());
    let tokens = serde_json::to_string_pretty(&tokens).map_err(|error| error.to_string())? + "\n";
    let limit = crate::design::CONTEXT_FILE_LIMIT;
    if design.len() as u64 > limit || tokens.len() as u64 > limit {
        return Err(format!(
            "The generated design system exceeds {limit} bytes per file."
        ));
    }

    let design_path = workspace.join(DESIGN_FILE);
    let tokens_path = workspace.join(TOKENS_FILE);
    let staged_design = stage(&workspace, &design)?;
    let staged_tokens = stage(&workspace, &tokens)?;
    let published_design = staged_design
        .persist_noclobber(&design_path)
        .map_err(|error| format!("Could not create {DESIGN_FILE}: {}", error.error))?;
    drop(published_design);
    if let Err(error) = staged_tokens.persist_noclobber(&tokens_path) {
        if crate::design::read_file(&workspace, DESIGN_FILE, limit).is_ok_and(|text| text == design)
        {
            fs::remove_file(&design_path).map_err(|cleanup| {
                format!("Could not create {TOKENS_FILE} or roll back {DESIGN_FILE}: {cleanup}")
            })?;
        }
        return Err(format!("Could not create {TOKENS_FILE}: {}", error.error));
    }
    Ok(json!({"designFile":DESIGN_FILE,"tokensFile":TOKENS_FILE}))
}

fn stage(workspace: &Path, contents: &str) -> Result<tempfile::NamedTempFile, String> {
    let mut file = tempfile::NamedTempFile::new_in(workspace).map_err(|error| error.to_string())?;
    file.write_all(contents.as_bytes())
        .map_err(|error| error.to_string())?;
    Ok(file)
}

#[cfg(test)]
mod tests;
