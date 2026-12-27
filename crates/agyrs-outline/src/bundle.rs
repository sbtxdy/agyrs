//! Single-parse AST bundle orchestration combining symbols, noise spans, and static imports.

use agyrs_core::lang::{FileLang, detect_file_lang};
use agyrs_core::{AstBundle, AstBundleRequest};
use std::path::Path;

use crate::lang::{count_source_lines, extract_outline_symbols_from_str};
use crate::sfc::extract_sfc_sections;
use crate::ts::extract::{TsCtx, extract_code_symbols_from_root, parse_tree_for_lang};
use crate::ts::imports;
use crate::ts::markup_config::extract_markup_config_symbols_from_root;
use crate::ts::noise::{
    collect_noise_spans_from_root, collect_sfc_non_script_noise, finalize_noise_spans,
};
use crate::ts::walk::{
    MAX_AST_ANALYSIS_BYTES, build_line_index, strip_utf8_bom, tree_sitter_language,
};

type CallRequest<'a> = (
    &'a dyn Fn() -> bool,
    &'a mut Option<agyrs_core::CallGraphFile>,
);

pub(crate) fn analyze_bundle(
    path: &Path,
    source: &str,
    req: AstBundleRequest,
    calls: Option<CallRequest<'_>>,
) -> AstBundle {
    let (clean, bom_bytes) = strip_utf8_bom(source);
    if clean.is_empty() || (!req.symbols && !req.noise_spans && !req.imports) {
        return AstBundle::default();
    }
    let Some(lang) = detect_file_lang(path) else {
        return AstBundle::default();
    };
    let within_ast_limit = clean.len() <= MAX_AST_ANALYSIS_BYTES;
    let want_noise = req.noise_spans && within_ast_limit;
    let want_imports = req.imports && within_ast_limit;

    if matches!(lang, FileLang::Vue | FileLang::Svelte) {
        let symbols = if req.symbols {
            extract_outline_symbols_from_str(path, clean)
        } else {
            Vec::new()
        };
        let mut raw_noise = Vec::new();
        let mut imp_out = Vec::new();
        if want_noise || want_imports {
            let line_index = want_noise.then(|| build_line_index(source));
            let sections = extract_sfc_sections(clean);
            for block in &sections.scripts {
                if let Some(tree) = parse_tree_for_lang(block.lang, block.content) {
                    let root = tree.root_node();
                    if let Some(ref idx) = line_index {
                        collect_noise_spans_from_root(
                            root,
                            block.lang,
                            block.content,
                            bom_bytes + block.byte_offset,
                            idx,
                            &mut raw_noise,
                        );
                    }
                    if want_imports {
                        imports::collect_ts_js_imports(
                            root,
                            block.content.as_bytes(),
                            block.lang,
                            block.line_offset,
                            &mut imp_out,
                        );
                    }
                }
            }
            if let Some(ref idx) = line_index {
                collect_sfc_non_script_noise(clean, &sections, bom_bytes, idx, &mut raw_noise);
            }
        }
        return AstBundle {
            symbols,
            noise_spans: finalize_noise_spans(raw_noise),
            imports: imp_out,
        };
    }

    if tree_sitter_language(lang).is_none() {
        return AstBundle {
            symbols: if req.symbols {
                extract_outline_symbols_from_str(path, clean)
            } else {
                Vec::new()
            },
            noise_spans: Vec::new(),
            imports: Vec::new(),
        };
    }

    if !req.symbols && !want_noise && !want_imports {
        return AstBundle::default();
    }
    if !req.symbols && !want_noise && want_imports && !imports::source_may_have_imports(lang, clean)
    {
        return AstBundle::default();
    }

    let Some(tree) = parse_tree_for_lang(lang, clean) else {
        return AstBundle::default();
    };
    let root = tree.root_node();

    let symbols = if req.symbols {
        let ctx = TsCtx::new(clean, count_source_lines(clean));
        match lang {
            FileLang::Html
            | FileLang::Css
            | FileLang::Json
            | FileLang::Toml
            | FileLang::Yaml
            | FileLang::Bash => extract_markup_config_symbols_from_root(lang, root, &ctx),
            FileLang::PowerShell if crate::ts::powershell::is_manifest(path) => {
                crate::ts::powershell::manifest_keys(root, &ctx, 0)
            }
            _ => extract_code_symbols_from_root(lang, root, &ctx),
        }
    } else {
        Vec::new()
    };

    let noise_spans = if want_noise {
        let line_index = build_line_index(source);
        let mut raw = Vec::new();
        collect_noise_spans_from_root(root, lang, clean, bom_bytes, &line_index, &mut raw);
        finalize_noise_spans(raw)
    } else {
        Vec::new()
    };

    let imp_out = if want_imports {
        imports::collect_imports_from_root(lang, root, clean.as_bytes())
    } else {
        Vec::new()
    };

    // Trace parses the original bytes and gates import extraction, even when
    // the bundle also needed symbols or noise. Share only identical inputs.
    if let Some((reserve, calls)) = calls
        && want_imports
        && bom_bytes == 0
        && lang.is_executable_code()
        && (imp_out.is_empty() || imports::source_may_have_imports(lang, clean))
        && reserve()
    {
        *calls = Some(crate::trace::extract_from_root(lang, clean, root));
    }

    AstBundle {
        symbols,
        noise_spans,
        imports: imp_out,
    }
}
