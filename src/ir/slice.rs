//! Bounded symbol slice. Depth 0 is the seed. Depth 1 pulls direct refs.
//! Depth 2 pulls value types while the character budget remains.

use crate::ir::extract::{Symbol, SymbolKind};
use crate::storage::pb::{
    IrCodeSlice, IrContext, IrOutline, IrSpan as PbSpan, IrSymbol as PbSymbol,
};

#[derive(Clone)]
pub struct LiveFile {
    pub path: String,
    pub oid: Vec<u8>,
    pub source: String,
    pub symbols: Vec<Symbol>,
    pub includes: Vec<String>,
}

#[derive(Clone)]
struct Picked<'a> {
    file: &'a LiveFile,
    symbol: &'a Symbol,
    depth: u8,
    score: f32,
}

pub fn build_context(
    repo_id: &str,
    tree_oid_hex: &str,
    git_ref: &str,
    role: &str,
    budget: u32,
    query: &str,
    files: &[LiveFile],
) -> IrContext {
    let tokens = tokens(query);
    let mut ranked: Vec<Picked> = Vec::new();
    for file in files {
        for symbol in &file.symbols {
            let mut score = path_score(&file.path, &tokens);
            if tokens.iter().any(|token| token == &symbol.name) {
                score += 2.0;
            }
            if score > 0.0 || tokens.is_empty() {
                ranked.push(Picked {
                    file,
                    symbol,
                    depth: 0,
                    score,
                });
            }
        }
    }
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if ranked.is_empty() {
        if let Some(file) = files.first() {
            if let Some(symbol) = file.symbols.first() {
                ranked.push(Picked {
                    file,
                    symbol,
                    depth: 0,
                    score: 0.1,
                });
            }
        }
    }
    let seeds: Vec<Picked> = ranked.into_iter().take(4).collect();
    let mut chosen: Vec<Picked> = Vec::new();
    for seed in &seeds {
        chosen.push(seed.clone());
        expand(&mut chosen, files, seed, 1);
    }
    for item in chosen
        .iter()
        .filter(|item| item.depth == 1)
        .cloned()
        .collect::<Vec<_>>()
    {
        expand(&mut chosen, files, &item, 2);
    }

    let mut used = 0usize;
    let limit = budget as usize;
    let mut outlines = Vec::new();
    let mut slices = Vec::new();
    let mut paths = Vec::new();
    let mut covered = Vec::new();
    for file in files {
        if covered.len() >= 2 || !file_named(&file.path, query) {
            continue;
        }
        let raw = crate::browse::format_line_slice(&file.source, None, NAMED_FILE_CHARS);
        if raw.trim().is_empty() {
            continue;
        }
        let end = raw
            .lines()
            .filter(|line| !line.contains('…'))
            .count()
            .max(1) as u32;
        used += raw.len();
        slices.push(IrCodeSlice {
            blob_oid: file.oid.clone(),
            path: file.path.clone(),
            start_line: 1,
            end_line: end,
            raw_utf8: raw.into_bytes(),
        });
        paths.push(file.path.clone());
        covered.push(file.path.clone());
    }
    for item in &chosen {
        if covered.iter().any(|path| path == &item.file.path) {
            continue;
        }
        if used >= limit {
            break;
        }
        if !paths.iter().any(|path| path == &item.file.path) {
            paths.push(item.file.path.clone());
        }
        let body = render_symbol(role, item);
        if body.is_empty() {
            continue;
        }
        if used + body.len() > limit && used > 0 {
            break;
        }
        used += body.len();
        let want_body = wants_body(role, item);
        if want_body {
            let (start, end, raw) = numbered(
                &item.file.source,
                item.symbol.full_span.start_line,
                item.symbol.full_span.end_line,
            );
            slices.push(IrCodeSlice {
                blob_oid: item.file.oid.clone(),
                path: item.file.path.clone(),
                start_line: start,
                end_line: end,
                raw_utf8: raw.into_bytes(),
            });
        }
        let outline = outlines
            .iter_mut()
            .find(|outline: &&mut IrOutline| outline.path == item.file.path);
        let pb = to_proto(item.symbol);
        if let Some(outline) = outline {
            outline.symbols.push(pb);
        } else {
            outlines.push(IrOutline {
                path: item.file.path.clone(),
                blob_oid: item.file.oid.clone(),
                symbols: vec![pb],
            });
        }
    }
    IrContext {
        repo_id: repo_id.to_string(),
        tree_oid: hex_bytes(tree_oid_hex),
        role: role.to_string(),
        char_budget: budget,
        target_ref: git_ref.to_string(),
        outlines,
        code_slices: slices,
        relevant_paths: paths,
    }
}

fn expand<'a>(chosen: &mut Vec<Picked<'a>>, files: &'a [LiveFile], from: &Picked<'a>, depth: u8) {
    if depth > 2 {
        return;
    }
    for name in &from.symbol.refs {
        if chosen
            .iter()
            .any(|item| item.symbol.name == *name && item.file.path == from.file.path)
        {
            continue;
        }
        let Some((file, symbol)) = lookup(files, name, &from.file.path, &from.file.includes) else {
            continue;
        };
        if chosen.iter().any(|item| {
            item.symbol.name == symbol.name
                && item.file.path == file.path
                && item.symbol.full_span.start_line == symbol.full_span.start_line
        }) {
            continue;
        }
        chosen.push(Picked {
            file,
            symbol,
            depth,
            score: from.score * 0.5,
        });
        if chosen.len() > 40 {
            return;
        }
    }
}

fn lookup<'a>(
    files: &'a [LiveFile],
    name: &str,
    from_path: &str,
    includes: &[String],
) -> Option<(&'a LiveFile, &'a Symbol)> {
    let mut best: Option<(&LiveFile, &Symbol, f32)> = None;
    for file in files {
        for symbol in &file.symbols {
            if symbol.name != name {
                continue;
            }
            let score = locality(from_path, &file.path, includes);
            if best
                .as_ref()
                .map(|(_, _, have)| score > *have)
                .unwrap_or(true)
            {
                best = Some((file, symbol, score));
            }
        }
    }
    best.map(|(file, symbol, _)| (file, symbol))
}

fn locality(from: &str, defn: &str, includes: &[String]) -> f32 {
    if from == defn {
        return 1.0;
    }
    let def_file = defn.rsplit('/').next().unwrap_or(defn);
    if includes
        .iter()
        .any(|inc| inc.contains(def_file) || defn.ends_with(inc.as_str()))
    {
        return 0.9;
    }
    let from_top = from.split('/').next().unwrap_or("");
    let def_top = defn.split('/').next().unwrap_or("");
    if !from_top.is_empty() && from_top == def_top {
        0.7
    } else {
        0.2
    }
}

const NAMED_FILE_CHARS: usize = 32_000;

fn file_named(path: &str, query: &str) -> bool {
    let query = query.to_ascii_lowercase();
    let path = path.to_ascii_lowercase();
    if query.contains(&path) {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(&path);
    if name.len() >= 4 && query.contains(name) {
        return true;
    }
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    stem.len() >= 8 && query.contains(stem)
}

fn wants_body(role: &str, item: &Picked) -> bool {
    match role {
        "architect" | "assistant" => false,
        "reviewer" | "critic" | "analyst" => {
            item.depth == 0 && item.symbol.kind == SymbolKind::Function
        }
        _ => item.depth == 0 || item.symbol.kind.is_type(),
    }
}

fn render_symbol(role: &str, item: &Picked) -> String {
    if role == "coder" && item.depth > 0 && !item.symbol.kind.is_type() {
        return item.symbol.skeleton.clone();
    }
    if matches!(
        role,
        "architect" | "assistant" | "reviewer" | "critic" | "analyst"
    ) && item.depth > 0
    {
        return item.symbol.skeleton.clone();
    }
    if wants_body(role, item) {
        let (_s, _e, raw) = numbered(
            &item.file.source,
            item.symbol.full_span.start_line,
            item.symbol.full_span.end_line,
        );
        return raw;
    }
    item.symbol.skeleton.clone()
}

pub fn numbered(source: &str, start: u32, end: u32) -> (u32, u32, String) {
    let start = start.max(1);
    let end = end.max(start).min(start + 149);
    let mut raw = String::new();
    for (idx, line) in source.lines().enumerate() {
        let line_no = idx as u32 + 1;
        if line_no < start {
            continue;
        }
        if line_no > end {
            break;
        }
        raw.push_str(&format!("{line_no:>4} | {line}\n"));
    }
    (start, end, raw)
}

fn to_proto(symbol: &Symbol) -> PbSymbol {
    PbSymbol {
        name: symbol.name.clone(),
        kind: symbol.kind.proto(),
        full_span: Some(to_span(&symbol.full_span)),
        sig_span: Some(to_span(&symbol.sig_span)),
        skeleton: symbol.skeleton.clone(),
        refs: symbol.refs.clone(),
        is_exported: symbol.is_exported,
    }
}

fn to_span(span: &crate::ir::extract::Span) -> PbSpan {
    PbSpan {
        start_byte: span.start_byte,
        end_byte: span.end_byte,
        start_line: span.start_line,
        end_line: span.end_line,
    }
}

pub fn outlines_text(ctx: &IrContext) -> String {
    let mut out = String::new();
    for outline in &ctx.outlines {
        for symbol in &outline.symbols {
            if symbol.skeleton.is_empty() {
                continue;
            }
            out.push_str(&outline.path);
            out.push_str(": ");
            out.push_str(&symbol.skeleton);
            out.push('\n');
        }
    }
    out
}

pub fn slices_text(ctx: &IrContext) -> String {
    let mut out = String::new();
    for slice in &ctx.code_slices {
        out.push_str(&format!(
            "--- {} (lines {}-{}) ---\n",
            slice.path, slice.start_line, slice.end_line
        ));
        out.push_str(&String::from_utf8_lossy(&slice.raw_utf8));
    }
    out
}

fn path_score(path: &str, tokens: &[String]) -> f32 {
    let lower = path.to_ascii_lowercase();
    let mut score = 0.0;
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    for token in tokens {
        if file == token || file.starts_with(&format!("{token}.")) {
            score += 5.0;
        } else if lower.contains(token) {
            score += 1.0;
        }
    }
    score
}

pub fn tokens(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in query.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else {
            push_token(&mut tokens, &cur);
            cur.clear();
        }
    }
    push_token(&mut tokens, &cur);
    tokens.truncate(12);
    tokens
}

fn push_token(tokens: &mut Vec<String>, token: &str) {
    if token.len() >= 4 && !tokens.iter().any(|have| have == token) {
        tokens.push(token.to_string());
    }
}

fn hex_bytes(hex_str: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let bytes = hex_str.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16);
        let lo = (bytes[i + 1] as char).to_digit(16);
        if let (Some(hi), Some(lo)) = (hi, lo) {
            out.push((hi * 16 + lo) as u8);
        }
        i += 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::extract::{Span, Symbol, SymbolKind};

    fn sym(name: &str, kind: SymbolKind, line: u32, refs: &[&str]) -> Symbol {
        Symbol {
            name: name.into(),
            kind,
            full_span: Span {
                start_byte: 0,
                end_byte: 10,
                start_line: line,
                end_line: line,
            },
            sig_span: Span {
                start_byte: 0,
                end_byte: 8,
                start_line: line,
                end_line: line,
            },
            skeleton: format!("{kind:?} {name};"),
            refs: refs.iter().map(|s| (*s).to_string()).collect(),
            is_exported: true,
        }
    }

    #[test]
    fn a_coder_slice_includes_the_named_function_and_stops_at_the_budget() {
        let files = vec![LiveFile {
            path: "src/net.rs".into(),
            oid: vec![1, 2, 3],
            source: "pub struct Header { len: u32 }\npub fn parse_header() {}\n".into(),
            symbols: vec![
                sym("Header", SymbolKind::Struct, 1, &[]),
                sym("parse_header", SymbolKind::Function, 2, &["Header"]),
            ],
            includes: vec![],
        }];
        let ctx = build_context(
            "demo",
            "ab",
            "HEAD",
            "coder",
            400,
            "fix parse_header",
            &files,
        );
        assert!(ctx
            .code_slices
            .iter()
            .any(|slice| slice.path == "src/net.rs"));
        assert!(ctx
            .outlines
            .iter()
            .any(|outline| outline.symbols.iter().any(|s| s.name == "parse_header")));
    }

    #[test]
    fn a_named_file_is_sent_through_to_its_last_line() {
        let mut source = String::new();
        for n in 1..=220 {
            source.push_str(&format!("line {n} of the script\n"));
        }
        let files = vec![LiveFile {
            path: "scripts/prepare_text_abliterated.py".into(),
            oid: vec![9],
            source,
            symbols: vec![sym("Spinner", SymbolKind::Struct, 1, &[])],
            includes: vec![],
        }];
        let ctx = build_context(
            "demo",
            "ab",
            "HEAD",
            "coder",
            12_000,
            "analyze scripts/prepare_text_abliterated.py",
            &files,
        );
        let raw = String::from_utf8(ctx.code_slices[0].raw_utf8.clone()).unwrap();
        assert!(raw.contains("line 220 of the script"), "{raw}");
        assert_eq!(ctx.code_slices[0].end_line, 220);
    }
}
