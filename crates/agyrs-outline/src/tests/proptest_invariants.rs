use crate::render::budget_pack::{
    LazySignatureSource, RenderedSection, assemble_budgeted_sections, format_symbol_line,
};
use crate::render::filter::FlatSymbol;
use crate::render::signatures::format_signature_item;
use agyrs_core::lang::FileLang;
use proptest::prelude::*;
use std::sync::Arc;

#[derive(Clone, Debug)]
struct SpecSym {
    name_idx: usize,
    exported: bool,
    has_field: bool,
    is_cjk: bool,
    is_match: bool,
}

fn build_outline_section(file_idx: usize, specs: &[SpecSym], with_lazy: bool) -> RenderedSection {
    let mut src_lines = Vec::new();
    let mut symbols = Vec::new();
    let mut line_no = 1usize;

    for (idx, spec) in specs.iter().enumerate() {
        let vis = if spec.exported { "pub " } else { "" };
        let label = if spec.is_cjk {
            format!("fn_中文_{}_{idx}", spec.name_idx)
        } else {
            format!("sym_{}_{idx}", spec.name_idx)
        };
        let is_struct = spec.has_field;
        let kind = if is_struct { "struct" } else { "function" }.to_string();
        let start_line = line_no;
        let fields = if is_struct {
            src_lines.push(format!("{vis}struct {label} {{"));
            src_lines.push("    pub value: usize,".to_string());
            src_lines.push("}".to_string());
            line_no += 3;
            vec!["value: usize".to_string()]
        } else {
            src_lines.push(format!("{vis}fn {label}(arg: usize) -> usize {{"));
            src_lines.push("    arg + 1".to_string());
            src_lines.push("}".to_string());
            line_no += 3;
            Vec::new()
        };
        let end_line = line_no - 1;
        symbols.push(FlatSymbol {
            kind,
            name: label,
            ancestors: Vec::new(),
            start_line,
            end_line,
            decl_line: start_line,
            depth: if idx % 3 == 2 { 1 } else { 0 },
            exported: spec.exported,
            has_exported_descendant: false,
            has_children: false,
            detail: None,
            fields,
            is_match: spec.is_match,
        });
    }

    let normalized: Arc<str> = Arc::from(src_lines.join("\n"));
    let line_refs: Vec<&str> = normalized.split('\n').collect();
    let header = format!("=== src/file_{file_idx}_中文.rs ===");
    let formatted_items: Vec<String> = symbols
        .iter()
        .map(|sym| {
            if with_lazy {
                format_signature_item(&line_refs, sym, Some(FileLang::Rust), true)
            } else {
                format_symbol_line(sym)
            }
        })
        .collect();
    let full_text = if formatted_items.is_empty() {
        header.clone()
    } else {
        format!("{header}\n{}", formatted_items.join("\n"))
    };
    let lazy_sigs = with_lazy
        .then(|| LazySignatureSource::new(Arc::clone(&normalized), Some(FileLang::Rust), false));

    RenderedSection::Outline {
        header,
        symbols,
        formatted_items: Some(formatted_items),
        lazy_sigs,
        full_text,
        is_filtered: false,
    }
}

fn spec_sym_strategy() -> impl Strategy<Value = SpecSym> {
    (
        0usize..=50usize,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(name_idx, exported, has_field, is_cjk, is_match)| SpecSym {
                name_idx,
                exported,
                has_field,
                is_cjk,
                is_match,
            },
        )
}

fn section_spec_strategy() -> impl Strategy<Value = (bool, bool, Vec<SpecSym>, String)> {
    (
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(spec_sym_strategy(), 1..=8),
        "[A-Za-z0-9_ \n中文🚀]{1,40}",
    )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn assemble_budgeted_sections_respects_dual_caps_and_is_deterministic(
        specs in prop::collection::vec(section_spec_strategy(), 0..=8),
        outlines_count in prop_oneof![Just(2usize), Just(25usize)],
        max_chars in 0usize..=4000usize,
        max_bytes in 0usize..=4000usize,
    ) {
        let sections: Vec<RenderedSection> = specs
            .iter()
            .enumerate()
            .map(|(idx, (is_outline, with_lazy, syms, static_txt))| {
                if *is_outline {
                    build_outline_section(idx, syms, *with_lazy)
                } else {
                    RenderedSection::Static {
                        full_text: format!("=== static_{idx} ===\n{static_txt}"),
                    }
                }
            })
            .collect();

        let first = assemble_budgeted_sections(&sections, outlines_count, max_chars, max_bytes);
        let second = assemble_budgeted_sections(&sections, outlines_count, max_chars, max_bytes);

        prop_assert_eq!(&first, &second, "budget packer must be strictly deterministic");
        prop_assert!(
            first.chars().count() <= max_chars,
            "char cap exceeded: {} > {max_chars}",
            first.chars().count()
        );
        prop_assert!(
            first.len() <= max_bytes,
            "byte cap exceeded: {} > {max_bytes}",
            first.len()
        );
    }
}
