//! Build appz.dev's public asset URLs from the bytes in its upload manifest.
use crate::static_cas::{
    LocalBlob, MAX_FILE_SIZE, ScannedFileEntry, ScannedTree, blob_id, has_content_hash, par_map,
    scan_output_dir,
};
use lol_html::{RewriteStrSettings, element, rewrite_str, text};
use percent_encoding::percent_decode_str;
use regex::{Match, Regex};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use tempfile::TempDir;
use url::Url;

type Aliases = HashMap<String, String>;

/// Aliases as one page sees them: URLs it pins keep their original name.
#[derive(Clone, Copy)]
struct PageAliases<'a> {
    all: &'a Aliases,
    pinned: &'a HashSet<String>,
}

impl PageAliases<'_> {
    fn get(&self, path: &str) -> Option<&String> {
        self.all.get(path).filter(|_| !self.pinned.contains(path))
    }
}

// Keep the original paths for runtime imports, SRI, service workers and incoming links.
// The aliases share CAS blobs with their originals unless a stylesheet was rewritten.
pub(crate) fn prepare_upload(root: &Path) -> Result<(ScannedTree, TempDir), String> {
    let mut tree = scan_output_dir(root)?;
    let dir = tempfile::tempdir().map_err(|e| format!("cannot stage upload: {e}"))?;
    let stage = Stage::create(&dir).map_err(|e| format!("cannot stage upload: {e}"))?;
    let mut occupied: HashSet<_> = tree.files.iter().map(|f| f.path.clone()).collect();
    let mut aliases = Aliases::new();
    let mut additions = Vec::new();
    let candidates: Vec<_> = tree
        .files
        .iter()
        .filter(|f| eligible(f) && !f.r#type.starts_with("text/css"))
        .collect();
    let imports = par_map(&candidates, |f| may_import_modules(f, &tree.blobs_by_hash));
    let mut renamable = Vec::new();
    for (file, may_import) in candidates.into_iter().zip(imports) {
        if !may_import? {
            renamable.push(file);
        }
    }
    // Parsing is strict, so leave the pages alone when there is nothing to rename.
    if !renamable.is_empty() {
        let pinned = used_by_preserved_styles(&tree)?;
        for file in renamable {
            if !pinned.contains(&file.path) {
                add_alias(file, &mut occupied, &mut aliases, &mut additions);
            }
        }
    }
    // All stylesheets see the same map. CSS imports can still use their original URL.
    let mut css_aliases = Aliases::new();
    let mut sheets: Vec<_> = tree
        .files
        .iter()
        .filter(|f| eligible(f) && f.r#type.starts_with("text/css"))
        .cloned()
        .collect();
    if !aliases.is_empty() {
        rewrite_blobs(
            sheets.iter_mut().collect(),
            &mut tree.blobs_by_hash,
            &stage,
            |source, base| Ok(rewrite_css(source, &base, &aliases)),
        )?;
    }
    for css in &sheets {
        add_alias(css, &mut occupied, &mut css_aliases, &mut additions);
    }
    aliases.extend(css_aliases);
    if !aliases.is_empty() {
        let pages = tree
            .files
            .iter_mut()
            .filter(|f| f.r#type.starts_with("text/html") && f.immutable != Some(true))
            .collect();
        rewrite_blobs(pages, &mut tree.blobs_by_hash, &stage, |source, base| {
            rewrite_html(source, base, &aliases)
        })?;
    }
    tree.files.extend(additions);
    tree.total_bytes = tree.files.iter().map(|f| f.size).sum();
    let live: HashSet<_> = tree.files.iter().map(|f| &f.hash).collect();
    tree.blobs_by_hash.retain(|hash, _| live.contains(hash));
    Ok((tree, dir))
}

/// Styles with framework hashes and styles inside HTML must stay as written.
/// Their resources keep their original URLs throughout the upload, including
/// preloads and other stylesheets. Two names cause two browser downloads.
fn used_by_preserved_styles(tree: &ScannedTree) -> Result<HashSet<String>, String> {
    let sheets: Vec<_> = tree
        .files
        .iter()
        .filter(|f| !eligible(f) && f.r#type.starts_with("text/css"))
        .collect();
    let used = par_map(&sheets, |file| {
        let bytes = read_blob(file, &tree.blobs_by_hash)?;
        Ok::<_, String>(css_paths(
            &String::from_utf8_lossy(&bytes),
            &file_url(&file.path),
        ))
    });
    let mut pinned: HashSet<_> = used
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    let pages: Vec<_> = tree
        .files
        .iter()
        .filter(|f| f.r#type.starts_with("text/html"))
        .collect();
    for used in par_map(&pages, |file| {
        let bytes = read_blob(file, &tree.blobs_by_hash)?;
        let source = String::from_utf8_lossy(&bytes);
        if let Some(base) = html_base(&source, file_url(&file.path))? {
            inline_css_paths(&source, &base)
        } else {
            Ok(HashSet::new())
        }
    }) {
        pinned.extend(used?);
    }
    Ok(pinned)
}

fn eligible(file: &ScannedFileEntry) -> bool {
    let mime = file.r#type.split(';').next().unwrap_or_default();
    let legacy_hash = file
        .path
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.'))
        .and_then(|(stem, _)| stem.rsplit_once(['-', '_']))
        .is_some_and(|(_, suffix)| {
            suffix.len() >= 8 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        });
    file.immutable != Some(true)
        && !legacy_hash
        && !has_content_hash(&file.path)
        && !file.path.ends_with("bundle.min.js")
        && (matches!(
            mime,
            "text/css" | "application/javascript" | "application/wasm" | "application/pdf"
        ) || ["image/", "font/", "audio/", "video/"]
            .iter()
            .any(|p| mime.starts_with(p)))
}

// Import targets can be expressions or resolved by an import map. A false
// positive only costs an alias; guessing the target can break module identity.
fn may_import_modules(
    file: &ScannedFileEntry,
    blobs: &HashMap<String, LocalBlob>,
) -> Result<bool, String> {
    static IMPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(?:import|from)\b").unwrap());
    if !file.r#type.starts_with("application/javascript") {
        return Ok(false);
    }
    let bytes = read_blob(file, blobs)?;
    Ok(std::str::from_utf8(&bytes).map_or(true, |js| IMPORT.is_match(js)))
}

fn add_alias(
    file: &ScannedFileEntry,
    occupied: &mut HashSet<String>,
    aliases: &mut Aliases,
    additions: &mut Vec<ScannedFileEntry>,
) {
    let Some((stem, ext)) = file.path.rsplit_once('.') else {
        return;
    };
    let suffix = &file.hash.trim_start_matches("b3:")[..10];
    let path = format!("{stem}-{suffix}.{ext}");
    if occupied.insert(path.clone()) {
        aliases.insert(file.path.clone(), suffix.to_owned());
        additions.push(ScannedFileEntry {
            path,
            immutable: Some(true),
            ..file.clone()
        });
    }
}

fn read_blob(
    file: &ScannedFileEntry,
    blobs: &HashMap<String, LocalBlob>,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(file.size);
    blobs[&file.hash]
        .open()
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .map_err(|e| format!("cannot read {}: {e}", file.path))?;
    if bytes.len() != file.size || blob_id(&bytes) != file.hash {
        return Err(format!(
            "{} changed during deploy; retry the deploy",
            file.path
        ));
    }
    Ok(bytes)
}

/// Rewrite every file in parallel, then apply the results in file order so
/// warnings, errors and the manifest do not depend on thread timing.
fn rewrite_blobs(
    files: Vec<&mut ScannedFileEntry>,
    blobs: &mut HashMap<String, LocalBlob>,
    stage: &Stage,
    rewrite: impl Fn(&str, Url) -> Result<String, String> + Sync,
) -> Result<(), String> {
    let results = par_map(&files, |file| rewrite_blob(file, blobs, stage, &rewrite));
    for (file, result) in files.into_iter().zip(results) {
        match result? {
            Rewrite::Unchanged => {}
            Rewrite::NotUtf8 => eprintln!(
                "warning: {} is not UTF-8; its asset references are not fingerprinted",
                file.path
            ),
            Rewrite::Staged { blob, size } => {
                file.size = size;
                file.hash.clone_from(&blob.hash);
                blobs.insert(blob.hash.clone(), blob);
            }
        }
    }
    Ok(())
}

enum Rewrite {
    Unchanged,
    NotUtf8,
    Staged { blob: LocalBlob, size: usize },
}

fn rewrite_blob(
    file: &ScannedFileEntry,
    blobs: &HashMap<String, LocalBlob>,
    stage: &Stage,
    rewrite: impl Fn(&str, Url) -> Result<String, String>,
) -> Result<Rewrite, String> {
    let bytes = read_blob(file, blobs)?;
    let Ok(source) = std::str::from_utf8(&bytes) else {
        return Ok(Rewrite::NotUtf8);
    };
    let updated = rewrite(source, file_url(&file.path))?;
    if updated == source {
        return Ok(Rewrite::Unchanged);
    }
    if updated.len() > MAX_FILE_SIZE {
        return Err(format!("{} exceeds 25 MB after fingerprinting", file.path));
    }
    let range = stage
        .append(updated.as_bytes())
        .map_err(|e| format!("cannot stage {}: {e}", file.path))?;
    Ok(Rewrite::Staged {
        blob: LocalBlob {
            hash: blob_id(updated.as_bytes()),
            path: stage.path.clone(),
            range: Some(range),
        },
        size: updated.len(),
    })
}

/// Rewritten content, all in one file: creating a file per page costs several
/// times more than rewriting the page, mostly in virus scanners.
struct Stage {
    path: PathBuf,
    file: Mutex<std::fs::File>,
}

impl Stage {
    fn create(dir: &TempDir) -> std::io::Result<Self> {
        let path = dir.path().join("rewritten");
        let file = Mutex::new(std::fs::File::create_new(&path)?);
        Ok(Self { path, file })
    }

    /// Returns the `(offset, length)` of `bytes` in the file.
    fn append(&self, bytes: &[u8]) -> std::io::Result<(u64, u64)> {
        let mut file = self.file.lock().unwrap();
        let offset = file.stream_position()?;
        file.write_all(bytes)?;
        Ok((offset, bytes.len() as u64))
    }
}

fn file_url(path: &str) -> Url {
    let mut url = Url::parse("https://appz.invalid/").unwrap();
    url.path_segments_mut()
        .unwrap()
        .clear()
        .extend(path[1..].split('/'));
    url
}

// The site path a same-site URL points at, without its query or fragment.
fn site_path(raw: &str, base: &Url) -> Option<String> {
    let path = &raw[..raw.find(['?', '#']).unwrap_or(raw.len())];
    if path.is_empty() || path.starts_with("//") || path.contains([':', '\\']) {
        return None;
    }
    let resolved = base.join(path).ok()?;
    if resolved.host_str() != Some("appz.invalid") {
        return None;
    }
    Some(
        percent_decode_str(resolved.path())
            .decode_utf8()
            .ok()?
            .into_owned(),
    )
}

fn rewrite_url(raw: &str, base: &Url, aliases: PageAliases) -> Option<String> {
    let end = raw.find(['?', '#']).unwrap_or(raw.len());
    let path = &raw[..end];
    let key = site_path(raw, base)?;
    let suffix = aliases.get(&key)?;
    let (stem, ext) = path.rsplit_once('.')?;
    if ext.contains('/') || key.rsplit_once('.')?.1 != percent_decode_str(ext).decode_utf8().ok()? {
        return None;
    }
    Some(format!("{stem}-{suffix}.{ext}{}", &raw[end..]))
}

/// The addresses in the `url()` tokens of a stylesheet.
fn css_urls(source: &str) -> impl Iterator<Item = Match<'_>> {
    // Consume comments and ordinary strings so their URL-like text stays literal.
    static TOKENS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?is)/\*.*?(?:\*/|$)|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\burl\(\s*(?:"(?P<dq>[^"\\]*)"|'(?P<sq>[^'\\]*)'|(?P<bare>[^\s()'"\\]+))\s*\)"#
    ).unwrap()
    });
    TOKENS
        .captures_iter(source)
        .filter_map(|cap| cap.name("dq").or(cap.name("sq")).or(cap.name("bare")))
}

/// The site paths a stylesheet loads.
fn css_paths(source: &str, base: &Url) -> Vec<String> {
    css_urls(source)
        .filter_map(|url| site_path(url.as_str(), base))
        .collect()
}

fn rewrite_css(source: &str, base: &Url, aliases: &Aliases) -> String {
    let pinned = HashSet::new();
    let aliases = PageAliases {
        all: aliases,
        pinned: &pinned,
    };
    let mut result = String::with_capacity(source.len());
    let mut copied = 0;
    for value in css_urls(source) {
        if let Some(url) = rewrite_url(value.as_str(), base, aliases) {
            result.push_str(&source[copied..value.start()]);
            result.push_str(&url);
            copied = value.end();
        }
    }
    result.push_str(&source[copied..]);
    result
}

fn rewrite_srcset(raw: &str, base: &Url, aliases: PageAliases) -> String {
    let mut rest = raw;
    let mut result = String::with_capacity(raw.len());
    while !rest.is_empty() {
        let start = rest.trim_start_matches(|c: char| c == ',' || c.is_ascii_whitespace());
        result.push_str(&rest[..rest.len() - start.len()]);
        let end = start
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(start.len());
        // Commas inside a URL are data. Trailing commas terminate the candidate.
        let token = &start[..end];
        let url = token.trim_end_matches(',');
        if let Some(updated) = rewrite_url(url, base, aliases) {
            result.push_str(&updated);
        } else {
            result.push_str(url);
        }
        result.push_str(&token[url.len()..]);
        rest = &start[end..];
        if url.len() == token.len() {
            let next = rest.find(',').unwrap_or(rest.len());
            result.push_str(&rest[..next]);
            rest = &rest[next..];
        }
    }
    result
}

fn html_base(source: &str, mut base: Url) -> Result<Option<Url>, String> {
    static BASE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<base\s").unwrap());
    if BASE.is_match(source) {
        let mut href = None;
        rewrite_str(
            source,
            RewriteStrSettings {
                element_content_handlers: vec![element!("base[href]", |el| {
                    if href.is_none() {
                        href = el.get_attribute("href");
                    }
                    Ok(())
                })],
                // Read-only collection must also accept pages rewriting skips.
                strict: false,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
        if let Some(href) = href {
            let Ok(url) = base.join(&href) else {
                return Ok(None);
            };
            if url.origin() != base.origin() {
                return Ok(None);
            }
            base = url;
        }
    }
    Ok(Some(base))
}

/// Only collect URLs: rewriting inline CSS can invalidate a CSP hash.
fn inline_css_paths(source: &str, base: &Url) -> Result<HashSet<String>, String> {
    let pinned = RefCell::new(HashSet::new());
    let mut style = String::new();
    rewrite_str(
        source,
        RewriteStrSettings {
            element_content_handlers: vec![
                element!("[style]", |el| {
                    if let Some(raw) = el.get_attribute("style") {
                        let css = raw
                            .replace("&quot;", "\"")
                            .replace("&#34;", "\"")
                            .replace("&#39;", "'")
                            .replace("&apos;", "'");
                        pinned.borrow_mut().extend(css_paths(&css, base));
                    }
                    Ok(())
                }),
                text!("style", |chunk| {
                    style.push_str(chunk.as_str());
                    if chunk.last_in_text_node() {
                        pinned.borrow_mut().extend(css_paths(&style, base));
                        style.clear();
                    }
                    Ok(())
                }),
            ],
            // Read-only collection must also accept pages rewriting skips.
            strict: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    Ok(pinned.into_inner())
}

fn rewrite_html(source: &str, base: Url, aliases: &Aliases) -> Result<String, String> {
    let Some(base) = html_base(source, base)? else {
        return Ok(source.to_owned());
    };
    // ES modules are keyed by URL, including when imported by other scripts.
    // Keep their entry points, preloads and integrity-pinned resources in sync.
    let mut pinned = inline_css_paths(source, &base)?;
    rewrite_str(
        source,
        RewriteStrSettings {
            element_content_handlers: vec![element!(
                r#"[integrity], script[type="module" i][src], link[rel~="modulepreload" i][href]"#,
                |el| {
                    for attr in ["src", "href", "poster"] {
                        if let Some(key) = el.get_attribute(attr).and_then(|r| site_path(&r, &base))
                        {
                            pinned.insert(key);
                        }
                    }
                    Ok(())
                }
            )],
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let aliases = PageAliases {
        all: aliases,
        pinned: &pinned,
    };
    rewrite_str(source, RewriteStrSettings {
        element_content_handlers: vec![element!(
            "script[src], link[href], link[imagesrcset], img[src], img[srcset], source[src], source[srcset], video[src], video[poster], audio[src], iframe[src], a[href]",
            |el| {
                if el.has_attribute("integrity") {
                    return Ok(());
                }
                for attr in ["src", "href", "poster"] {
                    if let Some(raw) = el.get_attribute(attr)
                        && let Some(url) = rewrite_url(&raw, &base, aliases)
                    {
                        el.set_attribute(attr, &url)?;
                    }
                }
                for attr in ["srcset", "imagesrcset"] {
                    if let Some(raw) = el.get_attribute(attr) {
                        let updated = rewrite_srcset(&raw, &base, aliases);
                        if updated != raw {
                            el.set_attribute(attr, &updated)?;
                        }
                    }
                }
                Ok(())
            }
        )], ..Default::default()
    }).map_err(|e| format!("cannot rewrite {base}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn upload_names_and_references_follow_the_final_bytes() {
        let site = tempfile::tempdir().unwrap();
        let root = site.path();
        fs::create_dir(root.join("css")).unwrap();
        fs::create_dir(root.join("pages")).unwrap();
        let css = "body { background: url('../photo.png?v=1#hero') }";
        let html = r#"<link href="../css/app.min.css"><link integrity="test" href="../css/app.min.css"><script src="/main.js"></script><img srcset="../photo.png 1x, //cdn.example/photo.png 2x"><img src="https://cdn.example/photo.png">"#;
        fs::write(root.join("css/app.min.css"), css).unwrap();
        fs::write(root.join("pages/index.html"), html).unwrap();
        fs::write(root.join("main.js"), "export {};").unwrap();
        for photo in ["first", "first", "second"] {
            fs::write(root.join("photo.png"), photo).unwrap();
            let (tree, _stage) = prepare_upload(root).unwrap();
            let img = format!(
                "photo-{}.png",
                &blake3::hash(photo.as_bytes()).to_hex()[..10]
            );
            let updated_css = css.replace("photo.png", &img);
            let sheet = format!(
                "app.min-{}.css",
                &blake3::hash(updated_css.as_bytes()).to_hex()[..10]
            );
            let js = format!("main-{}.js", &blake3::hash(b"export {};").to_hex()[..10]);
            // The integrity-pinned stylesheet keeps its URL on the whole page.
            let expected = html
                .replace("/main.js", &format!("/{js}"))
                .replace("../photo.png", &format!("../{img}"));
            let mut seen = HashSet::new();
            for entry in &tree.files {
                assert!(seen.insert(entry.path.clone()));
                let mut bytes = Vec::new();
                let mut blob = tree.blobs_by_hash[&entry.hash].open().unwrap();
                blob.read_to_end(&mut bytes).unwrap();
                assert_eq!(blob_id(&bytes), entry.hash);
                assert_eq!(bytes.len(), entry.size);
                if entry.path == "/pages/index.html" {
                    assert_eq!(bytes, expected.as_bytes());
                    assert_eq!(entry.immutable, None);
                } else if entry.path == format!("/css/{sheet}") {
                    assert_eq!(bytes, updated_css.as_bytes());
                    assert_eq!(entry.immutable, Some(true));
                }
            }
            assert_eq!(seen.len(), 7);
            for path in [format!("/{img}"), format!("/css/{sheet}"), format!("/{js}")] {
                assert!(seen.contains(&path));
            }
            assert_eq!(
                fs::read_to_string(root.join("pages/index.html")).unwrap(),
                html
            );
            assert_eq!(
                fs::read_to_string(root.join("css/app.min.css")).unwrap(),
                css
            );
        }
    }

    #[test]
    fn pinned_urls_and_scripts_importing_siblings_keep_one_name() {
        let aliases = Aliases::from([("/app.js".into(), "1234567890".into())]);
        let html = r#"<link rel=modulepreload href="/app.js"><script src="/app.js" integrity="x"></script>"#;
        assert_eq!(
            rewrite_html(html, file_url("/index.html"), &aliases).unwrap(),
            html
        );
        let site = tempfile::tempdir().unwrap();
        fs::write(site.path().join("main.js"), "import './chunk.js';").unwrap();
        fs::write(site.path().join("chunk.js"), "export {};").unwrap();
        let (tree, _stage) = prepare_upload(site.path()).unwrap();
        let paths: Vec<_> = tree.files.iter().map(|f| f.path.as_str()).collect();
        assert!(!paths.iter().any(|p| p.starts_with("/main-")));
        assert!(paths.iter().any(|p| p.starts_with("/chunk-")));
    }

    #[test]
    fn dynamic_imports_and_scoped_modules_keep_their_urls() {
        let site = tempfile::tempdir().unwrap();
        for (name, js) in [
            ("template.js", "import(`./chunk.js`)"),
            ("comment.js", "import(/* chunk */ './chunk.js')"),
            ("variable.js", "import(path)"),
            ("scoped.js", "import 'dep'"),
            (
                "reexport.js",
                "export { value } from /* sibling */ './chunk.js'",
            ),
            ("leaf.js", "export const value = 1"),
        ] {
            fs::write(site.path().join(name), js).unwrap();
        }
        let html = r#"<script type="importmap">{"scopes":{"/scoped.js":{"dep":"/leaf.js"}}}</script><link rel="modulepreload" href="/leaf.js"><script type="module" src="/scoped.js"></script><script type="module" src="/leaf.js"></script>"#;
        fs::write(site.path().join("index.html"), html).unwrap();
        let (tree, _stage) = prepare_upload(site.path()).unwrap();
        assert_eq!(
            tree.files
                .iter()
                .find(|f| f.path == "/index.html")
                .unwrap()
                .hash,
            blob_id(html.as_bytes())
        );
        let aliases: Vec<_> = tree
            .files
            .iter()
            .filter(|f| f.immutable == Some(true))
            .collect();
        assert_eq!(aliases.len(), 1);
        assert!(aliases[0].path.starts_with("/leaf-"));
    }

    #[test]
    fn existing_paths_bundles_and_external_bases_are_preserved() {
        let site = tempfile::tempdir().unwrap();
        let root = site.path();
        fs::write(root.join("a.png"), "abc").unwrap();
        let occupied = format!("a-{}.png", &blake3::hash(b"abc").to_hex()[..10]);
        fs::write(root.join(&occupied), "different").unwrap();
        fs::write(root.join("bundle.min.js"), "stable").unwrap();
        let html = "<base href='https://cdn.example/'><img src='/b.png'>";
        fs::write(root.join("index.html"), html).unwrap();
        fs::write(root.join("b.png"), "another").unwrap();
        fs::write(root.join(".appzignore"), "ignored.png\n").unwrap();
        fs::write(root.join("ignored.png"), "ignored").unwrap();
        let (tree, _stage) = prepare_upload(root).unwrap();
        assert_eq!(tree.files.len(), 6);
        let entry = tree
            .files
            .iter()
            .find(|f| f.path == format!("/{occupied}"))
            .unwrap();
        assert_eq!(entry.hash, blob_id(b"different"));
        assert!(
            tree.files
                .iter()
                .any(|f| f.path == "/index.html" && f.hash == blob_id(html.as_bytes()))
        );
    }

    #[test]
    fn relative_urls_respect_the_base_and_srcset_keeps_data_and_descriptors() {
        let aliases = Aliases::from([("/media/hero image.png".into(), "1234567890".into())]);
        let source = r#"<base href="/media/"><img srcset="data:image/png;base64,abc 1x, hero%20image.png?v=2#x 2x">"#;
        let updated = rewrite_html(source, file_url("/pages/index.html"), &aliases).unwrap();
        assert_eq!(
            updated,
            source.replace("image.png?v", "image-1234567890.png?v")
        );
        let css = r#"/* url('hero image.png') */ a{content:"url('hero image.png')";background:url("hero image.png")}"#;
        assert_eq!(
            rewrite_css(css, &file_url("/media/main.css"), &aliases),
            css.replace(
                "background:url(\"hero image.png",
                "background:url(\"hero image-1234567890.png"
            )
        );
    }

    #[test]
    fn an_asset_has_one_url_when_a_hashed_stylesheet_uses_it() {
        // Astro and Vite name their stylesheets by content, so those are not rewritten.
        let site = tempfile::tempdir().unwrap();
        let root = site.path();
        fs::create_dir(root.join("_astro")).unwrap();
        fs::write(root.join("font.woff2"), "font").unwrap();
        fs::write(root.join("logo.png"), "logo").unwrap();
        let css = "@font-face{src:url(/font.woff2)}";
        fs::write(root.join("_astro/Base.5SZZONoQ.css"), css).unwrap();
        let html = r#"<link rel="preload" href="/font.woff2" as="font"><link rel="stylesheet" href="/_astro/Base.5SZZONoQ.css"><img src="/logo.png">"#;
        fs::write(root.join("index.html"), html).unwrap();
        let (tree, _stage) = prepare_upload(root).unwrap();
        let read = |path: &str| {
            let entry = tree.files.iter().find(|f| f.path == path).unwrap();
            String::from_utf8(read_blob(entry, &tree.blobs_by_hash).unwrap()).unwrap()
        };
        assert_eq!(read("/_astro/Base.5SZZONoQ.css"), css);
        let page = read("/index.html");
        assert!(page.contains(r#"href="/font.woff2""#), "{page}");
        assert!(page.contains(r#"src="/logo-"#), "{page}");
        assert!(!tree.files.iter().any(|f| f.path.starts_with("/font-")));
    }

    #[test]
    fn an_asset_has_one_url_when_styles_inside_the_page_use_it() {
        let aliases = Aliases::from(
            ["/font.woff2", "/a.png", "/b.png", "/c.png", "/logo.png"]
                .map(|path| (path.to_owned(), "1234567890".to_owned())),
        );
        let html = r#"<link rel="preload" href="/font.woff2"><link rel="preload" href="/a.png"><link rel="preload" href="/b.png"><link rel="preload" href="/c.png"><style>/* never closed</style><style>a>b{color:red}@font-face{src:url("/font.woff2")}</style><p style="background:url('/a.png')"></p><p style="background:url(&quot;/b.png&quot;)"></p><p style="background:url(&#39;/c.png&#39;)"></p><img src="/logo.png">"#;
        assert_eq!(
            rewrite_html(html, file_url("/index.html"), &aliases).unwrap(),
            html.replace("/logo.png", "/logo-1234567890.png")
        );
    }

    #[test]
    fn inline_and_external_styles_on_the_same_page_share_asset_urls() {
        let site = tempfile::tempdir().unwrap();
        let root = site.path();
        fs::write(root.join("font.woff2"), "font").unwrap();
        fs::write(root.join("app.css"), "@font-face{src:url(/font.woff2)}").unwrap();
        fs::write(root.join("index.html"), r#"<link rel="preload" href="/font.woff2"><link rel="stylesheet" href="/app.css"><style>@font-face{src:url(/font.woff2)}</style>"#).unwrap();
        let (tree, _stage) = prepare_upload(root).unwrap();
        let page = tree.files.iter().find(|f| f.path == "/index.html").unwrap();
        let page = String::from_utf8(read_blob(page, &tree.blobs_by_hash).unwrap()).unwrap();
        assert!(page.contains(r#"href="/font.woff2""#), "{page}");
        let sheet = tree
            .files
            .iter()
            .find(|f| f.path.starts_with("/app-"))
            .unwrap();
        let sheet = String::from_utf8(read_blob(sheet, &tree.blobs_by_hash).unwrap()).unwrap();
        assert!(sheet.contains("url(/font.woff2)"), "{sheet}");
    }

    #[test]
    fn pages_are_not_parsed_when_nothing_can_be_renamed() {
        // Strict parsing rejects this markup, which browsers accept.
        let html = "<select><xmp><script></script></select>";
        for script in [None, Some("import './x.js'")] {
            let site = tempfile::tempdir().unwrap();
            fs::write(site.path().join("index.html"), html).unwrap();
            if let Some(js) = script {
                fs::write(site.path().join("main.js"), js).unwrap();
            }
            let (tree, _stage) = prepare_upload(site.path()).unwrap();
            let page = tree.files.iter().find(|f| f.path == "/index.html").unwrap();
            assert_eq!(page.hash, blob_id(html.as_bytes()));
        }
    }

    #[test]
    fn preserved_html_is_collected_without_rejecting_its_markup() {
        for html in [
            "<select><xmp><script></script></select>",
            "<base href='/media/'><select><xmp><script></script></select>",
            "<style>@font-face{src:url(/font.woff2)}</style>",
        ] {
            let site = tempfile::tempdir().unwrap();
            fs::write(site.path().join("snapshot.hash.html"), html).unwrap();
            fs::write(site.path().join("logo.png"), "logo").unwrap();
            fs::write(site.path().join("font.woff2"), "font").unwrap();
            let (tree, _stage) = prepare_upload(site.path()).unwrap();
            let page = tree
                .files
                .iter()
                .find(|f| f.path == "/snapshot.hash.html")
                .unwrap();
            assert_eq!(page.hash, blob_id(html.as_bytes()));
            assert!(tree.files.iter().any(|f| f.path.starts_with("/logo-")));
            if html.contains("@font-face") {
                assert!(!tree.files.iter().any(|f| f.path.starts_with("/font-")));
            }
        }
    }

    #[test]
    fn every_page_rewritten_in_parallel_keeps_its_own_bytes() {
        let site = tempfile::tempdir().unwrap();
        let root = site.path();
        fs::write(root.join("logo.png"), "logo").unwrap();
        fs::write(root.join("app.js"), "console.log(1)").unwrap();
        for i in 0..64 {
            // Every fourth page pins app.js; pages 60.. share one content.
            let module = if i % 4 == 0 { "type=module" } else { "" };
            let text = "x".repeat(i.min(60));
            fs::write(
                root.join(format!("p{i}.html")),
                format!("<script {module} src=/app.js></script><img src=/logo.png>{text}"),
            )
            .unwrap();
        }
        let (tree, _stage) = prepare_upload(root).unwrap();
        let order: Vec<_> = tree.files.iter().map(|f| f.path.clone()).collect();
        for i in 0..64 {
            let path = format!("/p{i}.html");
            let entry = tree.files.iter().find(|f| f.path == path).unwrap();
            let html = String::from_utf8(read_blob(entry, &tree.blobs_by_hash).unwrap()).unwrap();
            assert!(html.contains("src=\"/logo-"), "{path}: {html}");
            assert_eq!(html.contains("/app.js"), i % 4 == 0, "{path}: {html}");
            assert_eq!(html.matches('x').count(), i.min(60), "{path}");
        }
        let (again, _stage) = prepare_upload(root).unwrap();
        assert!(again.files.iter().map(|f| &f.path).eq(&order));
    }
}
