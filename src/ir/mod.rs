//! Content-addressed semantic IR.
//!
//! A Git blob is compiled once. A tree is a front-coded manifest of paths.
//! A turn receives a role-sized slice of that IR, not the raw tree.

pub(crate) mod extract;
mod git;
mod hunks;
mod manifest;
mod slice;
mod store;
mod templates;

use crate::storage::pb::{IrBlob, IrContext, IrSpan as PbSpan, IrSymbol as PbSymbol};
use crate::storage::Storage;
use anyhow::Context;
use extract::{Extracted, Symbol};
use prost::Message;
use slice::LiveFile;
use std::path::Path;
use std::sync::Arc;

pub use git::{allow_other_owners, grep_repo, read_range, resolve_tree, symbol_search, tree_oid};
pub use hunks::align_diff_in_repo;
pub use store::ensure_schema as store_ready;

static PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
const TURN_FILES: usize = 8;
const BACKGROUND_FILES: usize = 16;

#[derive(Clone, Debug)]
pub struct CachedSpan {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Prepared {
    pub text: String,
    pub binary: Vec<u8>,
    pub spans: Vec<CachedSpan>,
    /// Tree id of the ref that was sliced. Callers render from `text`.
    #[allow(dead_code)]
    pub tree_oid: String,
}

pub fn char_budget(model: &str) -> u32 {
    let lower = model.to_ascii_lowercase();
    const CLOUD: &[&str] = &[
        "gemini",
        "groq",
        "mistral",
        "openai",
        "claude",
        "huggingface",
        "copilot",
        "codex",
        "aichat",
    ];
    if CLOUD.iter().any(|name| lower.contains(name)) {
        64_000
    } else {
        12_000
    }
}

pub fn small_budget(budget: u32) -> bool {
    budget < 24_000
}

#[allow(dead_code)]
pub fn small_model(model: &str) -> bool {
    small_budget(char_budget(model))
}

pub async fn materialize(
    db: Arc<Storage>,
    repo: &Path,
    repo_id: &str,
    git_ref: &str,
    query: &str,
    role: &str,
    model: &str,
    budget_override: Option<u32>,
    node_id: &str,
    channel: &str,
) -> Prepared {
    match build(
        db,
        repo,
        repo_id,
        git_ref,
        query,
        role,
        model,
        budget_override,
        node_id,
        channel,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(err) => {
            tracing::warn!("semantic ir skipped: {err:#}");
            Prepared::default()
        }
    }
}

async fn build(
    db: Arc<Storage>,
    repo: &Path,
    repo_id: &str,
    git_ref: &str,
    query: &str,
    role: &str,
    model: &str,
    budget_override: Option<u32>,
    node_id: &str,
    channel: &str,
) -> anyhow::Result<Prepared> {
    store::ensure_schema(&db).await?;
    let git_ref = if git_ref.trim().is_empty() {
        "HEAD"
    } else {
        git_ref.trim()
    };
    let repo_buf = repo.to_path_buf();
    let git_ref_owned = git_ref.to_string();
    let (tree_oid, files) =
        tokio::task::spawn_blocking(move || git::resolve_tree(&repo_buf, &git_ref_owned))
            .await
            .context("tree walk task")??;
    let mut packed_entries: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|file| (file.path.clone(), file.oid.clone()))
        .collect();
    let oid_len = packed_entries
        .first()
        .map(|(_, oid)| oid.len())
        .unwrap_or(20) as u8;
    let mut manifest = match store::get_tree(&db, &tree_oid).await {
        Ok(Some(bytes)) => manifest::unpack_tree_manifest(&bytes).ok(),
        _ => None,
    };
    if manifest.is_none() && (oid_len == 20 || oid_len == 32) {
        if let Ok(packed) = manifest::pack_tree_manifest(&mut packed_entries, oid_len) {
            let _ =
                store::put_tree(&db, &tree_oid, &packed.zstd_bytes, packed.file_count as i64).await;
            manifest = manifest::unpack_tree_manifest(&packed.zstd_bytes).ok();
        }
    }
    let loaded = crate::repo_rules::load_snapshot(repo, git_ref, query).loaded;
    let mut selected = select_files(&files, query, &loaded);
    if let Some(manifest) = &manifest {
        selected.retain(|file| {
            manifest
                .path_to_blob
                .get(&file.path)
                .is_some_and(|oid| oid == &file.oid)
        });
    }
    let live = load_files(&db, repo, &selected).await?;
    let budget = budget_override
        .filter(|&b| b > 0)
        .unwrap_or_else(|| char_budget(model));
    let mut context = slice::build_context(repo_id, &tree_oid, git_ref, role, budget, query, &live);
    if let Some(manifest) = &manifest {
        for code in &context.code_slices {
            let Some(paths) = manifest.blob_to_paths.get(&code.blob_oid) else {
                continue;
            };
            for path in paths {
                if !context.relevant_paths.iter().any(|have| have == path) {
                    context.relevant_paths.push(path.clone());
                }
            }
        }
    }
    let text = render_context(&context, node_id, channel, model, small_budget(budget));
    let binary = encode_context(&context);
    let spans = context
        .code_slices
        .iter()
        .map(|code| CachedSpan {
            path: code.path.clone(),
            start_line: code.start_line,
            end_line: code.end_line,
            text: String::from_utf8_lossy(&code.raw_utf8).into_owned(),
        })
        .collect();
    let extra = extra_files(&files, &selected);
    let db_bg = db.clone();
    let repo_bg = repo.to_path_buf();
    tokio::spawn(async move {
        let _ = index_extra(db_bg, repo_bg, extra).await;
    });
    Ok(Prepared {
        text,
        binary,
        spans,
        tree_oid,
    })
}

async fn load_files(
    db: &Storage,
    repo: &Path,
    selected: &[&git::TreeFile],
) -> anyhow::Result<Vec<LiveFile>> {
    let oids: Vec<String> = selected.iter().map(|file| git::hex(&file.oid)).collect();
    let have = store::known(db, &oids).await?;
    let repo_buf = repo.to_path_buf();
    let oid_list = oids.clone();
    let _permit = PERMITS.acquire().await.context("ir permit")?;
    let bodies = tokio::task::spawn_blocking(move || git::read_blobs(&repo_buf, &oid_list))
        .await
        .unwrap_or_default();
    drop(_permit);
    let mut live = Vec::new();
    for file in selected {
        let oid_hex = git::hex(&file.oid);
        let Some((_, bytes)) = bodies.iter().find(|(oid, _)| oid == &oid_hex) else {
            continue;
        };
        let source = String::from_utf8_lossy(bytes).into_owned();
        let extracted = if have.iter().any(|known| known == &oid_hex) {
            decode_or_extract(db, &oid_hex, &file.path, &source).await?
        } else {
            let extracted = extract::extract(&file.path, &source);
            save_blob(db, &oid_hex, &file.oid, &extracted).await?;
            extracted
        };
        live.push(LiveFile {
            path: file.path.clone(),
            oid: file.oid.clone(),
            source,
            symbols: extracted.symbols,
            includes: extracted.includes,
        });
    }
    Ok(live)
}

async fn index_extra(
    db: Arc<Storage>,
    repo: std::path::PathBuf,
    files: Vec<git::TreeFile>,
) -> anyhow::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let refs: Vec<&git::TreeFile> = files.iter().collect();
    let _ = load_files(&db, &repo, &refs).await?;
    Ok(())
}

fn select_files<'a>(
    files: &'a [git::TreeFile],
    query: &str,
    loaded: &[String],
) -> Vec<&'a git::TreeFile> {
    let tokens = slice::tokens(query);
    let mut scored: Vec<(i32, &'a git::TreeFile)> = files
        .iter()
        .filter(|file| !git::skipped_path(&file.path))
        .filter(|file| !crate::repo_rules::skip_unnamed_rule(&file.path, query, loaded))
        .filter(|file| {
            git::source_extension(&file.path)
                || crate::repo_rules::query_names_file(&file.path, query)
                || tokens
                    .iter()
                    .any(|token| file.path.to_ascii_lowercase().contains(token))
        })
        .map(|file| {
            let lower = file.path.to_ascii_lowercase();
            let mut score = 0;
            for token in &tokens {
                if lower.rsplit('/').next() == Some(token.as_str()) || lower.contains(token) {
                    score += 2;
                }
            }
            if query.contains(&file.path) {
                score += 8;
            }
            (score, file)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
    if scored.iter().all(|(score, _)| *score == 0) {
        scored.truncate(TURN_FILES);
    } else {
        scored.retain(|(score, _)| *score > 0);
        scored.truncate(TURN_FILES);
    }
    scored.into_iter().map(|(_, file)| file).collect()
}

fn extra_files(all: &[git::TreeFile], selected: &[&git::TreeFile]) -> Vec<git::TreeFile> {
    all.iter()
        .filter(|file| git::source_extension(&file.path) && !git::skipped_path(&file.path))
        .filter(|file| !selected.iter().any(|chosen| chosen.path == file.path))
        .take(BACKGROUND_FILES)
        .cloned()
        .collect()
}

async fn decode_or_extract(
    db: &Storage,
    oid: &str,
    path: &str,
    source: &str,
) -> anyhow::Result<Extracted> {
    if let Some(bytes) = store::get_blob(db, oid).await? {
        if let Some(extracted) = decode_extracted(&bytes) {
            return Ok(extracted);
        }
    }
    let extracted = extract::extract(path, source);
    Ok(extracted)
}

fn decode_extracted(zstd_bytes: &[u8]) -> Option<Extracted> {
    let raw = zstd::bulk::decompress(zstd_bytes, 2 * 1024 * 1024).ok()?;
    let blob = IrBlob::decode(raw.as_slice()).ok()?;
    Some(Extracted {
        language: blob.language,
        includes: blob.includes,
        symbols: blob.symbols.into_iter().map(symbol_from_proto).collect(),
    })
}

fn symbol_from_proto(symbol: PbSymbol) -> Symbol {
    let full = symbol.full_span.unwrap_or_default();
    let sig = symbol.sig_span.unwrap_or_default();
    Symbol {
        name: symbol.name,
        kind: kind_from_proto(symbol.kind),
        full_span: span_from_proto(&full),
        sig_span: span_from_proto(&sig),
        skeleton: symbol.skeleton,
        refs: symbol.refs,
        is_exported: symbol.is_exported,
    }
}

fn span_from_proto(span: &PbSpan) -> extract::Span {
    extract::Span {
        start_byte: span.start_byte,
        end_byte: span.end_byte,
        start_line: span.start_line,
        end_line: span.end_line,
    }
}

fn kind_from_proto(kind: i32) -> extract::SymbolKind {
    match kind {
        1 => extract::SymbolKind::Function,
        2 => extract::SymbolKind::Struct,
        3 => extract::SymbolKind::Enum,
        4 => extract::SymbolKind::Type,
        5 => extract::SymbolKind::Macro,
        6 => extract::SymbolKind::Trait,
        7 => extract::SymbolKind::Impl,
        _ => extract::SymbolKind::File,
    }
}

async fn save_blob(
    db: &Storage,
    oid_hex: &str,
    oid: &[u8],
    extracted: &Extracted,
) -> anyhow::Result<()> {
    let blob = IrBlob {
        blob_oid: oid.to_vec(),
        language: extracted.language.clone(),
        includes: extracted.includes.clone(),
        symbols: extracted.symbols.iter().map(symbol_to_proto).collect(),
    };
    let mut raw = Vec::new();
    blob.encode(&mut raw)?;
    let packed = zstd::bulk::compress(&raw, 3).unwrap_or(raw);
    let defined = format!(
        " {} ",
        extracted
            .symbols
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let referenced = format!(
        " {} ",
        extracted
            .symbols
            .iter()
            .flat_map(|s| s.refs.iter().map(|r| r.as_str()))
            .collect::<Vec<_>>()
            .join(" ")
    );
    store::put_blob(
        db,
        oid_hex,
        &extracted.language,
        &packed,
        &defined,
        &referenced,
    )
    .await
}

fn symbol_to_proto(symbol: &Symbol) -> PbSymbol {
    PbSymbol {
        name: symbol.name.clone(),
        kind: symbol.kind.proto(),
        full_span: Some(span_to_proto(&symbol.full_span)),
        sig_span: Some(span_to_proto(&symbol.sig_span)),
        skeleton: symbol.skeleton.clone(),
        refs: symbol.refs.clone(),
        is_exported: symbol.is_exported,
    }
}

fn span_to_proto(span: &extract::Span) -> PbSpan {
    PbSpan {
        start_byte: span.start_byte,
        end_byte: span.end_byte,
        start_line: span.start_line,
        end_line: span.end_line,
    }
}

pub fn render_context(
    ctx: &IrContext,
    node_id: &str,
    channel: &str,
    model: &str,
    small: bool,
) -> String {
    let short = ctx
        .tree_oid
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let material = templates::Material {
        node_id: node_id.to_string(),
        role: if ctx.role.is_empty() {
            "coder".into()
        } else {
            ctx.role.clone()
        },
        channel: channel.to_string(),
        model_id: model.to_string(),
        target_ref: if ctx.target_ref.is_empty() {
            "HEAD".into()
        } else {
            ctx.target_ref.clone()
        },
        tree_oid_short: if short.is_empty() {
            "none".into()
        } else {
            short
        },
        is_local_small: small,
        round: 0,
        avoid_notes: Vec::new(),
        exemplars: Vec::new(),
        contract_outlines: slice::outlines_text(ctx),
        source_slices: slice::slices_text(ctx),
        candidate_diff: String::new(),
        previous_delta: Vec::new(),
        open_issues: Vec::new(),
        relevant_paths: ctx.relevant_paths.clone(),
    };
    templates::render(&material)
        .unwrap_or_else(|_| format!("{}\n{}", slice::outlines_text(ctx), slice::slices_text(ctx)))
}

pub fn encode_context(ctx: &IrContext) -> Vec<u8> {
    let mut raw = Vec::new();
    if ctx.encode(&mut raw).is_err() {
        return Vec::new();
    }
    zstd::bulk::compress(&raw, 3).unwrap_or(raw)
}

pub fn decode_context(bytes: &[u8]) -> Option<IrContext> {
    let raw = zstd::bulk::decompress(bytes, 8 * 1024 * 1024).ok()?;
    IrContext::decode(raw.as_slice()).ok()
}

pub fn span_hit(spans: &[CachedSpan], spec: &str) -> Option<String> {
    let (path, range) = crate::browse::parse_read_spec(spec).ok()?;
    // A path with no line window is a request for the file. A symbol slice
    // from the last turn is not that file.
    let (start, end) = range?;
    let end = end.min(start + 149);
    for span in spans {
        if !span.path.eq_ignore_ascii_case(&path) {
            continue;
        }
        if span.start_line <= start as u32 && span.end_line >= end as u32 {
            return Some(span.text.clone());
        }
    }
    None
}

#[cfg(test)]
mod span_tests {
    use super::*;

    #[test]
    fn unnamed_loaded_rule_files_stay_out_of_select_files() {
        let files = vec![
            git::TreeFile {
                path: "AGENTS.md".into(),
                oid: vec![1],
            },
            git::TreeFile {
                path: ".xmeshd.rules".into(),
                oid: vec![2],
            },
            git::TreeFile {
                path: "src/net.rs".into(),
                oid: vec![3],
            },
        ];
        let loaded = vec!["AGENTS.md".into(), ".xmeshd.rules".into()];
        let unnamed = select_files(&files, "fix parse_header", &loaded);
        assert!(unnamed.iter().any(|file| file.path == "src/net.rs"));
        assert!(!unnamed.iter().any(|file| file.path == "AGENTS.md"));
        assert!(!unnamed.iter().any(|file| file.path == ".xmeshd.rules"));
        let named = select_files(&files, "read AGENTS.md and .xmeshd.rules", &loaded);
        assert!(named.iter().any(|file| file.path == "AGENTS.md"));
        assert!(named.iter().any(|file| file.path == ".xmeshd.rules"));
    }

    #[test]
    fn a_symbol_slice_does_not_answer_a_whole_file_read() {
        let spans = vec![CachedSpan {
            path: "scripts/prepare_text_abliterated.py".into(),
            start_line: 1,
            end_line: 5,
            text: "class Spinner:\n    pass\n".into(),
        }];
        assert!(span_hit(&spans, "scripts/prepare_text_abliterated.py").is_none());
        assert!(span_hit(&spans, "scripts/prepare_text_abliterated.py:1-40").is_none());
        assert!(span_hit(&spans, "scripts/prepare_text_abliterated.py:1-5")
            .unwrap()
            .contains("Spinner"));
    }
}

pub fn alignment_note(repo: &Path, diff: &str) -> String {
    match align_diff_in_repo(repo, diff) {
        Ok(aligned) => format!(
            "aligned the candidate against the tree ({} lines)",
            aligned.lines().count()
        ),
        Err(err) => format!("hunk alignment rejected the candidate: {err}"),
    }
}
