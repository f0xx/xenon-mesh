//! Tree-sitter extraction for Rust, C, and Python.
//!
//! Other text files become one file-level span so a slice can still quote
//! them. The grammar does not expand macros or includes.

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Parser, Query, QueryCursor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Function,
    Struct,
    Enum,
    Type,
    Macro,
    Trait,
    Impl,
    File,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Type => "type",
            Self::Macro => "macro",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::File => "file",
        }
    }

    pub fn proto(self) -> i32 {
        match self {
            Self::Function => 1,
            Self::Struct => 2,
            Self::Enum => 3,
            Self::Type => 4,
            Self::Macro => 5,
            Self::Trait => 6,
            Self::Impl => 7,
            Self::File => 8,
        }
    }

    pub fn is_type(self) -> bool {
        matches!(self, Self::Struct | Self::Enum | Self::Type)
    }
}

#[derive(Debug, Clone)]
pub struct Span {
    pub start_byte: u32,
    pub end_byte: u32,
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub full_span: Span,
    pub sig_span: Span,
    pub skeleton: String,
    pub refs: Vec<String>,
    pub is_exported: bool,
}

#[derive(Debug, Clone)]
pub struct Extracted {
    pub language: String,
    pub includes: Vec<String>,
    pub symbols: Vec<Symbol>,
}

pub fn language_for_path(path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".rs") {
        Some("rust")
    } else if lower.ends_with(".c")
        || lower.ends_with(".h")
        || lower.ends_with(".cc")
        || lower.ends_with(".cpp")
        || lower.ends_with(".hpp")
        || lower.ends_with(".hh")
    {
        Some("c")
    } else if lower.ends_with(".py") {
        Some("python")
    } else {
        None
    }
}

pub fn extract(path: &str, src: &str) -> Extracted {
    let Some(language) = language_for_path(path) else {
        return lexical_file(path, src);
    };
    match language {
        "rust" => parse(
            language,
            &tree_sitter_rust::LANGUAGE.into(),
            RUST_QUERY,
            src,
        ),
        "c" => parse(language, &tree_sitter_c::LANGUAGE.into(), C_QUERY, src),
        "python" => parse(
            language,
            &tree_sitter_python::LANGUAGE.into(),
            PY_QUERY,
            src,
        ),
        _ => lexical_file(path, src),
    }
}

const RUST_QUERY: &str = r#"
(function_item) @function
(struct_item) @struct
(enum_item) @enum
(trait_item) @trait
(impl_item) @impl
(type_item) @type
(macro_definition) @macro
"#;

const C_QUERY: &str = r#"
(function_definition) @function
(struct_specifier body: (field_declaration_list)) @struct
(enum_specifier body: (enumerator_list)) @enum
(type_definition) @type
(preproc_def) @macro
(preproc_function_def) @macro
"#;

const PY_QUERY: &str = r#"
(function_definition) @function
(class_definition) @struct
"#;

fn parse(language: &str, lang: &tree_sitter::Language, query_src: &str, src: &str) -> Extracted {
    let mut parser = Parser::new();
    if parser.set_language(lang).is_err() {
        return lexical_file(language, src);
    }
    let Some(tree) = parser.parse(src, None) else {
        return lexical_file(language, src);
    };
    let Ok(query) = Query::new(lang, query_src) else {
        return lexical_file(language, src);
    };
    let bytes = src.as_bytes();
    let includes = includes_of(language, src);
    let mut symbols = Vec::new();
    let mut cursor = QueryCursor::new();
    let names = query.capture_names();
    let mut matches = cursor.matches(&query, tree.root_node(), bytes);
    while let Some(matched) = matches.next() {
        for cap in matched.captures {
            let label = names.get(cap.index as usize).copied().unwrap_or("");
            if let Some(symbol) = symbol_from(cap.node, label, bytes) {
                if symbols.len() < 200 {
                    symbols.push(symbol);
                }
            }
        }
    }
    symbols.sort_by_key(|symbol| symbol.full_span.start_byte);
    symbols.dedup_by(|a, b| a.name == b.name && a.full_span.start_byte == b.full_span.start_byte);
    Extracted {
        language: language.to_string(),
        includes,
        symbols,
    }
}

fn symbol_from(node: Node, label: &str, src: &[u8]) -> Option<Symbol> {
    let kind = match label {
        "function" => SymbolKind::Function,
        "struct" => SymbolKind::Struct,
        "enum" => SymbolKind::Enum,
        "type" => SymbolKind::Type,
        "macro" => SymbolKind::Macro,
        "trait" => SymbolKind::Trait,
        "impl" => SymbolKind::Impl,
        _ => return None,
    };
    if node
        .parent()
        .is_some_and(|parent| parent.kind() == "field_declaration")
    {
        return None;
    }
    let name = symbol_name(node, src).unwrap_or_else(|| kind.as_str().to_string());
    let full = span_of(node);
    let sig = signature_span(node, &full);
    let raw_sig = text_at(src, sig.start_byte, sig.end_byte);
    let skeleton = normalize_whitespace(&raw_sig)
        .chars()
        .take(500)
        .collect::<String>();
    let exported = export_flag(&raw_sig, kind);
    let refs = refs_in(node, src, &name);
    Some(Symbol {
        name,
        kind,
        full_span: full,
        sig_span: sig,
        skeleton,
        refs,
        is_exported: exported,
    })
}

fn export_flag(raw_sig: &str, kind: SymbolKind) -> bool {
    if raw_sig.contains("fn ")
        || raw_sig.contains("struct ")
        || raw_sig.contains("enum ")
        || raw_sig.contains("trait ")
        || raw_sig.contains("type ")
    {
        return raw_sig.contains("pub ") || raw_sig.contains("pub(");
    }
    if matches!(
        kind,
        SymbolKind::Function | SymbolKind::Struct | SymbolKind::Enum
    ) {
        return !raw_sig.split_whitespace().any(|word| word == "static");
    }
    true
}

fn symbol_name(node: Node, src: &[u8]) -> Option<String> {
    if let Some(name) = node.child_by_field_name("name") {
        return name.utf8_text(src).ok().map(|text| text.to_string());
    }
    if let Some(declarator) = node.child_by_field_name("declarator") {
        return find_identifier(declarator, src);
    }
    None
}

fn find_identifier(node: Node, src: &[u8]) -> Option<String> {
    if node.kind() == "identifier"
        || node.kind() == "type_identifier"
        || node.kind() == "field_identifier"
    {
        return node.utf8_text(src).ok().map(|text| text.to_string());
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(name) = find_identifier(child, src) {
            return Some(name);
        }
    }
    None
}

fn signature_span(node: Node, full: &Span) -> Span {
    if let Some(body) = node.child_by_field_name("body") {
        return Span {
            start_byte: full.start_byte,
            end_byte: body.start_byte() as u32,
            start_line: full.start_line,
            end_line: body.start_position().row as u32 + 1,
        };
    }
    let end = (full.start_byte + 180).min(full.end_byte);
    Span {
        start_byte: full.start_byte,
        end_byte: end,
        start_line: full.start_line,
        end_line: full.start_line,
    }
}

fn span_of(node: Node) -> Span {
    Span {
        start_byte: node.start_byte() as u32,
        end_byte: node.end_byte() as u32,
        start_line: node.start_position().row as u32 + 1,
        end_line: node.end_position().row as u32 + 1,
    }
}

fn text_at(src: &[u8], start: u32, end: u32) -> String {
    let start = start as usize;
    let end = (end as usize).min(src.len()).max(start);
    String::from_utf8_lossy(&src[start..end]).into_owned()
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn refs_in(node: Node, src: &[u8], own: &str) -> Vec<String> {
    let text = node.utf8_text(src).unwrap_or("");
    let mut refs = Vec::new();
    let mut token = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else {
            push_ref(&mut refs, &token, own);
            token.clear();
        }
    }
    push_ref(&mut refs, &token, own);
    refs.truncate(32);
    refs
}

fn push_ref(refs: &mut Vec<String>, token: &str, own: &str) {
    if token.len() < 3 || token == own || is_noise(token) || refs.iter().any(|have| have == token) {
        return;
    }
    if token
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_uppercase())
    {
        refs.push(token.to_string());
    }
}

fn is_noise(token: &str) -> bool {
    matches!(
        token,
        "u8" | "u16"
            | "u32"
            | "u64"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "usize"
            | "isize"
            | "bool"
            | "void"
            | "int"
            | "long"
            | "char"
            | "self"
            | "Self"
            | "mut"
            | "let"
            | "pub"
            | "fn"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "type"
            | "use"
            | "mod"
            | "const"
            | "static"
            | "return"
            | "if"
            | "else"
            | "for"
            | "while"
            | "match"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "true"
            | "false"
            | "NULL"
            | "size_t"
            | "println"
            | "eprintln"
            | "vec"
            | "String"
            | "str"
            | "Option"
            | "Result"
    )
}

fn includes_of(language: &str, src: &str) -> Vec<String> {
    let mut includes = Vec::new();
    for line in src.lines().take(400) {
        let trimmed = line.trim();
        let path = if language == "c" && trimmed.starts_with("#include") {
            trimmed.split('"').nth(1).or_else(|| {
                trimmed
                    .split('<')
                    .nth(1)
                    .and_then(|rest| rest.split('>').next())
            })
        } else if language == "rust" && trimmed.starts_with("use ") {
            Some(
                trimmed
                    .trim_start_matches("use ")
                    .trim_end_matches(';')
                    .trim(),
            )
        } else if language == "python"
            && (trimmed.starts_with("import ") || trimmed.starts_with("from "))
        {
            Some(trimmed)
        } else {
            None
        };
        if let Some(path) = path {
            if !path.is_empty() && !includes.iter().any(|have: &String| have == path) {
                includes.push(path.to_string());
            }
        }
        if includes.len() == 40 {
            break;
        }
    }
    includes
}

fn lexical_file(path: &str, src: &str) -> Extracted {
    let lines = src.lines().count() as u32;
    let end = src.len().min(12_000) as u32;
    Extracted {
        language: "text".into(),
        includes: Vec::new(),
        symbols: vec![Symbol {
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            kind: SymbolKind::File,
            full_span: Span {
                start_byte: 0,
                end_byte: end,
                start_line: 1,
                end_line: lines.max(1).min(120),
            },
            sig_span: Span {
                start_byte: 0,
                end_byte: src.lines().next().map(|line| line.len()).unwrap_or(0) as u32,
                start_line: 1,
                end_line: 1,
            },
            skeleton: src.lines().next().unwrap_or("").chars().take(200).collect(),
            refs: Vec::new(),
            is_exported: true,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_functions_and_structs_keep_their_spans() {
        let src = "\
pub struct Header { len: u32 }\n\
pub fn parse_header(buf: &[u8]) -> Header {\n    Header { len: buf.len() as u32 }\n}\n";
        let extracted = extract("src/net.rs", src);
        assert_eq!(extracted.language, "rust");
        let names: Vec<_> = extracted.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Header"), "{names:?}");
        assert!(names.contains(&"parse_header"), "{names:?}");
        let func = extracted
            .symbols
            .iter()
            .find(|s| s.name == "parse_header")
            .unwrap();
        assert!(func.is_exported);
        assert!(func.full_span.start_line >= 2);
        assert!(func.skeleton.contains("parse_header"));
        assert!(!func.skeleton.contains("buf.len"));
    }

    #[test]
    fn a_c_function_is_not_static_when_it_is_exported() {
        let src = "static int hidden(void) { return 1; }\nint visible(int n) { return n; }\n";
        let extracted = extract("src/demo.c", src);
        let hidden = extracted
            .symbols
            .iter()
            .find(|s| s.name == "hidden")
            .unwrap();
        let visible = extracted
            .symbols
            .iter()
            .find(|s| s.name == "visible")
            .unwrap();
        assert!(!hidden.is_exported);
        assert!(visible.is_exported);
    }
}
