use openlatex_document::{Document, NodeKind, utf8_to_utf16, utf16_to_utf8};

#[test]
fn utf16_positions_convert_only_at_complete_unicode_scalar_boundaries() {
    let text = "A😀e\u{301}\r\n";
    assert_eq!(utf16_to_utf8(text, 0).unwrap(), 0);
    assert_eq!(utf16_to_utf8(text, 1).unwrap(), 1);
    assert!(utf16_to_utf8(text, 2).is_err());
    assert_eq!(utf16_to_utf8(text, 3).unwrap(), 5);
    assert_eq!(utf16_to_utf8(text, 5).unwrap(), 8);
    assert_eq!(utf8_to_utf16(text, 8).unwrap(), 5);
    assert!(utf8_to_utf16(text, 3).is_err());
}

#[test]
fn editing_a_heading_changes_only_its_payload_and_preserves_crlf_labels_and_macros() {
    let source = "% exact preamble\r\n\\section{Old title}\\label{sec:kept}\r\nThe   \\custom{UNCHANGED}   text.\r\n";
    let mut document = Document::new(source.to_owned());
    let projection = document.projection();
    let heading = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Heading)
        .unwrap();
    document
        .edit_node(projection.revision, heading.id, "New 20% & title")
        .unwrap();
    assert_eq!(
        document.source(),
        "% exact preamble\r\n\\section{New 20\\% \\& title}\\label{sec:kept}\r\nThe   \\custom{UNCHANGED}   text.\r\n"
    );
}

#[test]
fn unknown_macro_and_environment_bodies_are_not_exposed_as_editable_prose() {
    let source = "Before \\sealed[optional]{DO NOT TOUCH}.\n\\begin{customregion}\nHidden \\emph{body}\n\\end{customregion}\nAfter prose.\n";
    let document = Document::new(source.to_owned());
    let projection = document.projection();
    for literal in ["DO NOT TOUCH", "Hidden", "body"] {
        let start = source.find(literal).unwrap();
        assert!(
            !projection
                .nodes
                .iter()
                .any(|node| node.kind != NodeKind::Protected
                    && node.content.start <= start
                    && start < node.content.end),
            "unknown construct exposed {literal}"
        );
    }
    assert!(
        projection
            .nodes
            .iter()
            .any(|node| node.kind == NodeKind::Prose
                && source[node.content.clone()].contains("After prose"))
    );
    assert_eq!(document.source(), source);
}

#[test]
fn malformed_intermediate_source_is_preserved_without_guessing_an_argument_end() {
    let source = "Before\r\n\\section{Unclosed café 😀\r\n";
    let mut document = Document::new(source.to_owned());
    let projection = document.projection();
    assert!(
        !projection
            .nodes
            .iter()
            .any(|node| node.kind == NodeKind::Heading)
    );
    let protected = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Protected)
        .unwrap();
    assert!(
        document
            .edit_node(projection.revision, protected.id, "Replacement")
            .is_err()
    );
    assert_eq!(document.source(), source);
}

#[test]
fn stale_projection_ids_cannot_edit_a_different_source_span() {
    let mut document = Document::new("\\section{First}\n\\section{Second}\n".into());
    let projection = document.projection();
    let headings: Vec<_> = projection
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Heading)
        .collect();
    document
        .edit_node(
            projection.revision,
            headings[0].id,
            "Much longer first title",
        )
        .unwrap();
    assert!(
        document
            .edit_node(projection.revision, headings[1].id, "Wrong replacement")
            .is_err()
    );
    assert_eq!(
        document.source(),
        "\\section{Much longer first title}\n\\section{Second}\n"
    );
}

#[test]
fn every_declared_canonical_structure_has_a_precise_editable_source_payload() {
    let content = include_str!("../../../tests/fixtures/canonical-article/sections/content.tex");
    let main = include_str!("../../../tests/fixtures/canonical-article/main.tex");
    let source = format!("{content}\n{main}");
    let document = Document::new(source);
    let projection = document.projection();
    for kind in [
        NodeKind::Prose,
        NodeKind::Heading,
        NodeKind::Emphasis,
        NodeKind::Strong,
        NodeKind::ListItem,
        NodeKind::InlineMath,
        NodeKind::DisplayMath,
        NodeKind::TableCell,
        NodeKind::Caption,
        NodeKind::Citation,
        NodeKind::Reference,
    ] {
        assert!(
            projection.nodes.iter().any(|node| node.kind == kind),
            "missing supported structure {kind:?}"
        );
    }
}

#[test]
fn table_cell_edits_preserve_alignment_separators_and_other_cells() {
    let mut document =
        Document::new("\\begin{tabular}{lr}\n Red & 12 \\\\\n Blue & 24\n\\end{tabular}".into());
    let projection = document.projection();
    let cell = projection
        .nodes
        .iter()
        .find(|node| {
            node.kind == NodeKind::TableCell && &document.source()[node.content.clone()] == "12"
        })
        .unwrap();
    document
        .edit_node(projection.revision, cell.id, "15 & 20")
        .unwrap();
    assert_eq!(
        document.source(),
        "\\begin{tabular}{lr}\n Red & 15 \\& 20 \\\\\n Blue & 24\n\\end{tabular}"
    );
}

#[test]
fn math_and_reference_controls_keep_their_distinct_source_semantics() {
    let mut document=Document::new("\\begin{equation}\\label{eq:kept}\n E=mc^2\n\\end{equation}\nSee \\ref{eq:kept} and \\cite{book2026}.".into());
    let projection = document.projection();
    let math = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::DisplayMath)
        .unwrap();
    document
        .edit_node(projection.revision, math.id, "E = \\frac{p^2}{2m}")
        .unwrap();
    assert!(document.source().contains("\\label{eq:kept}"));
    assert!(document.source().contains("E = \\frac{p^2}{2m}"));
    let projection = document.projection();
    let reference = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Reference)
        .unwrap();
    assert!(
        document
            .edit_node(projection.revision, reference.id, "bad}\\input{private")
            .is_err()
    );
    assert!(document.source().contains("\\ref{eq:kept}"));
}

#[test]
fn macro_definitions_optional_arguments_and_verbatim_are_protected_as_a_whole() {
    let source = "\\newcommand{\\sealed}[2][default]{DEFINITION #1 #2}\n\\verb|RAW % \\section{not a heading}|\nSafe after.\n";
    let document = Document::new(source.into());
    let projection = document.projection();
    for literal in ["default", "DEFINITION", "RAW", "not a heading"] {
        let start = source.find(literal).unwrap();
        assert!(
            !projection
                .nodes
                .iter()
                .any(|node| node.editable && node.content.contains(&start)),
            "exposed {literal}"
        );
    }
    assert!(
        projection
            .nodes
            .iter()
            .any(|node| node.editable && source[node.content.clone()].contains("Safe after."))
    );
}

#[test]
fn lexical_changes_do_not_expose_later_text_using_invalid_token_assumptions() {
    let source = "Safe before.\n\\catcode`\\%=12\n% not necessarily a comment\n\\section{unsafe}\n";
    let document = Document::new(source.into());
    let projection = document.projection();
    let unsafe_start = source.find("unsafe").unwrap();
    assert!(
        !projection
            .nodes
            .iter()
            .any(|node| node.editable && node.content.contains(&unsafe_start))
    );
}

#[test]
fn token_spans_cover_original_unicode_crlf_and_malformed_text_without_loss() {
    for source in [
        "café 😀\r\n\\section{Title}% comment\r\n",
        "\\unknown[option]{Unclosed 😀",
        "a\\%b $x_1$ & \u{301}",
    ] {
        let document = Document::new(source.into());
        let projection = document.projection();
        let mut next = 0;
        for token in &projection.tokens {
            assert_eq!(token.span.start, next);
            assert!(
                source.is_char_boundary(token.span.start)
                    && source.is_char_boundary(token.span.end)
            );
            next = token.span.end;
        }
        assert_eq!(next, source.len());
    }
}

#[test]
fn redefined_commands_do_not_inherit_the_original_structure_editor() {
    let source = "\\renewcommand{\\section}[1]{\\textbf{OVERRIDE #1}}\n\\section{Custom semantics}\nIndependent prose.";
    let projection = Document::new(source.into()).projection();
    let custom = source.find("Custom semantics").unwrap();
    assert!(
        !projection
            .nodes
            .iter()
            .any(|node| node.editable && node.content.contains(&custom))
    );
    assert!(
        projection.nodes.iter().any(
            |node| node.editable && source[node.content.clone()].contains("Independent prose.")
        )
    );
}

#[test]
fn short_caption_braces_do_not_prematurely_end_optional_arguments() {
    let source = "\\caption[Short {]} title]{Long title}";
    let mut document = Document::new(source.into());
    let projection = document.projection();
    let caption = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Caption)
        .unwrap();
    document
        .edit_node(projection.revision, caption.id, "New title")
        .unwrap();
    assert_eq!(document.source(), "\\caption[Short {]} title]{New title}");
}

#[test]
fn literal_backslashes_carets_and_tildes_remain_editable_after_reprojection() {
    let value = "20% & {braces} \\ ^ ~ 😀";
    let mut document = Document::new("Original prose".into());
    let projection = document.projection();
    let prose = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Prose && node.editable)
        .unwrap();
    document
        .edit_node(projection.revision, prose.id, value)
        .unwrap();
    let projected = document.projection();
    assert!(
        projected
            .nodes
            .iter()
            .any(|node| node.kind == NodeKind::Prose
                && node.editable
                && node.text.as_deref() == Some(value))
    );
}

#[test]
fn deleting_the_last_prose_keeps_an_exact_empty_insertion_target() {
    let mut document = Document::new("Original prose".into());
    let projection = document.projection();
    let prose = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Prose && node.editable)
        .unwrap();
    document
        .edit_node(projection.revision, prose.id, "")
        .unwrap();
    let empty = document.projection();
    let anchor = empty
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Prose && node.editable && node.content == (0..0))
        .unwrap();
    document
        .edit_node(empty.revision, anchor.id, "Continued prose")
        .unwrap();
    assert_eq!(document.source(), "Continued prose");
}

#[test]
fn multiline_list_items_keep_their_paragraphs_and_nested_structures_in_one_item_span() {
    let source = "\\begin{itemize}\n\\item First line.\nContinued prose.\n\nSecond paragraph.\n\\begin{enumerate}\\item Nested item.\\end{enumerate}\n\\item Next item.\n\\end{itemize}";
    let projection = Document::new(source.into()).projection();
    let first = projection
        .nodes
        .iter()
        .find(|node| {
            node.kind == NodeKind::ListItem && source[node.source.clone()].contains("First line.")
        })
        .unwrap();
    assert!(source[first.content.clone()].contains("Second paragraph."));
    assert!(source[first.content.clone()].contains("Nested item."));
    assert!(!source[first.content.clone()].contains("Next item."));
}

#[test]
fn formatting_a_decoded_literal_selection_wraps_only_its_exact_source_bytes() {
    let source = "A\\%😀 café and \\custom{kept}.";
    let document = Document::new(source.into());
    let projection = document.projection();
    let prose = projection
        .nodes
        .iter()
        .find(|node| {
            node.kind == NodeKind::Prose
                && node.editable
                && node
                    .text
                    .as_deref()
                    .is_some_and(|text| text.starts_with("A%😀"))
        })
        .unwrap();
    let patch = projection
        .format_patch(source, prose.id, 1..5, NodeKind::Strong)
        .unwrap();
    let mut changed = Document::new(source.into());
    changed.replace(0, patch.span, &patch.replacement).unwrap();
    assert_eq!(
        changed.source(),
        "A\\textbf{\\%😀 }café and \\custom{kept}."
    );
}

#[test]
fn removing_emphasis_from_part_of_a_payload_preserves_the_other_styled_bytes() {
    let source = "\\emph{one two three}";
    let projection = Document::new(source.into()).projection();
    let emphasis = projection
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Emphasis)
        .unwrap();
    let patch = projection
        .format_patch(source, emphasis.id, 4..7, NodeKind::Emphasis)
        .unwrap();
    let mut changed = Document::new(source.into());
    changed.replace(0, patch.span, &patch.replacement).unwrap();
    assert_eq!(changed.source(), "\\emph{one }two\\emph{ three}");
}
