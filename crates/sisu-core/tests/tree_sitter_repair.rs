use std::fs;

use sisu_core::repair::tree_sitter::{
    LanguageError, PatchError, SliceKind, apply_patch, extract_imports, parser_for_path,
    slice_at_line, slice_at_position,
};

#[test]
fn initializes_every_grammar() {
    let examples = [
        ("main.RS", "fn main() {}"),
        ("types.pyi", "def greet() -> str: ..."),
        ("module.mts", "export const value: number = 1;"),
        (
            "view.tsx",
            "const view = (label: string) => <p>{label}</p>;",
        ),
        ("view.jsx", "const view = <p>Hello</p>;"),
        ("module.cjs", "module.exports = {};"),
        ("page.htm", "<main><p>Hello</p></main>"),
        ("style.css", "p { color: red; }"),
        ("data.json", r#"{"hello":true}"#),
    ];
    for (path, source) in examples {
        let mut parser = parser_for_path(path).unwrap();
        let tree = parser.parse(source, None).unwrap();
        assert!(!tree.root_node().has_error(), "{path}: {source}");
    }
    assert!(matches!(
        parser_for_path("README.txt"),
        Err(LanguageError::UnsupportedPath(_))
    ));
}

#[test]
fn extracts_top_level_imports_as_written() {
    let rust =
        "use std::{\n    fmt,\n    io,\n};\nfn f() { use std::fs; }\npub use other::Thing;\n";
    assert_eq!(
        extract_imports("main.rs", rust).unwrap(),
        ["use std::{\n    fmt,\n    io,\n};", "pub use other::Thing;"]
    );

    let python = "from __future__ import annotations\nimport os as operating_system\nfrom pathlib import (\n    Path,\n)\ndef f():\n    import json\n";
    assert_eq!(
        extract_imports("main.py", python).unwrap(),
        [
            "from __future__ import annotations",
            "import os as operating_system",
            "from pathlib import (\n    Path,\n)",
        ]
    );

    let tsx = "import type { Props } from './types';\nimport './styles.css';\nconst f = () => import('./lazy');\n";
    assert_eq!(
        extract_imports("view.tsx", tsx).unwrap(),
        [
            "import type { Props } from './types';",
            "import './styles.css';"
        ]
    );
    assert_eq!(
        extract_imports("style.css", "@import url('theme.css');\np { color: red; }").unwrap(),
        ["@import url('theme.css');"]
    );
    assert!(extract_imports("data.json", "{}").unwrap().is_empty());
}

#[test]
fn selects_clean_function_method_and_struct_ranges() {
    let source = "// café\nfn first() {}\nfn target() -> i32 {\n    42\n}\nfn last() {}\n";
    let slice = slice_at_line("main.rs", source, 4).unwrap();
    assert_eq!(slice.kind, SliceKind::EnclosingScope);
    assert_eq!((slice.start_line, slice.end_line), (3, 5));
    assert_eq!(slice.text, "fn target() -> i32 {\n    42\n}");
    let start = source.find("fn target").unwrap();
    assert_eq!(slice.byte_range, start..start + slice.text.len());

    let source = "struct Store {\n    value: i32,\n}\nimpl Store {\n    fn value(&self) -> i32 {\n\n        self.value\n    }\n}\n";
    let slice = slice_at_line("store.rs", source, 2).unwrap();
    assert_eq!(slice.kind, SliceKind::EnclosingScope);
    assert_eq!((slice.start_line, slice.end_line), (1, 3));
    assert_eq!(slice.text, "struct Store {\n    value: i32,\n}");

    let slice = slice_at_line("store.rs", source, 6).unwrap();
    assert_eq!(slice.kind, SliceKind::EnclosingScope);
    assert_eq!((slice.start_line, slice.end_line), (5, 8));
    assert_eq!(
        slice.text,
        "fn value(&self) -> i32 {\n\n        self.value\n    }"
    );

    let python = "class Store:\n    @property\n    def value(self):\n        return 42\n";
    let slice = slice_at_line("store.py", python, 4).unwrap();
    assert_eq!((slice.start_line, slice.end_line), (2, 4));
    assert_eq!(
        slice.text,
        "@property\n    def value(self):\n        return 42"
    );
}

#[test]
fn selects_tsx_export_and_avoids_a_sibling_binding() {
    let source = "export const view = (label: string) => (\n    <p>{label}</p>\n);\nconst healthy = 42, render = () => <div />;\n";
    let slice = slice_at_line("view.tsx", source, 2).unwrap();
    assert_eq!(slice.kind, SliceKind::EnclosingScope);
    assert_eq!((slice.start_line, slice.end_line), (1, 3));
    assert_eq!(
        slice.text,
        "export const view = (label: string) => (\n    <p>{label}</p>\n);"
    );

    let line = source.lines().nth(3).unwrap();
    let column = line.find("<div").unwrap() + 1;
    let slice = slice_at_position("view.tsx", source, 4, column).unwrap();
    assert_eq!(slice.text, "render = () => <div />");
}

#[test]
fn selects_only_the_function_valued_class_field() {
    let source = "class View {\n    render = () => {\n        return <p />;\n    };\n    healthy() { return true; }\n}\n";
    for error_line in [2, 3] {
        let slice = slice_at_line("view.tsx", source, error_line).unwrap();
        assert_eq!(slice.kind, SliceKind::EnclosingScope);
        assert_eq!((slice.start_line, slice.end_line), (2, 4));
        assert_eq!(slice.text, "render = () => {\n        return <p />;\n    }");
    }
}

#[test]
fn slices_through_recoverable_syntax_errors() {
    let source =
        "fn before() {}\nfn broken() -> i32 {\n    let value = ;\n    value\n}\nfn after() {}\n";
    let tree = parser_for_path("main.rs")
        .unwrap()
        .parse(source, None)
        .unwrap();
    assert!(tree.root_node().has_error());

    let slice = slice_at_line("main.rs", source, 3).unwrap();
    assert_eq!(slice.kind, SliceKind::EnclosingScope);
    assert_eq!((slice.start_line, slice.end_line), (2, 5));
    assert_eq!(
        slice.text,
        "fn broken() -> i32 {\n    let value = ;\n    value\n}"
    );
}

#[test]
fn uses_a_line_window_when_tree_sitter_cannot_recover_the_declaration() {
    let source = "fn before() {}\nfn broken() {\n    let value = 42;\nfn after() {}\n";
    let slice = slice_at_line("main.rs", source, 3).unwrap();
    assert_eq!(slice.kind, SliceKind::LineWindow);
    assert_eq!((slice.start_line, slice.end_line), (1, 4));
    assert_eq!(slice.text, source);
}

#[test]
fn line_windows_clamp_at_file_edges() {
    let lines: Vec<_> = (1..=40)
        .map(|number| format!("// line {number}\r\n"))
        .collect();
    let source = lines.concat();
    for (line, start, end) in [(1, 1, 16), (20, 5, 35), (40, 25, 40)] {
        let slice = slice_at_line("main.rs", &source, line).unwrap();
        assert_eq!(slice.kind, SliceKind::LineWindow);
        assert_eq!((slice.start_line, slice.end_line), (start, end));
        assert_eq!(slice.text, lines[start - 1..end].concat());
        assert_eq!(slice.text, &source[slice.byte_range]);
    }
    assert!(slice_at_line("main.rs", &source, 0).is_err());
    assert!(slice_at_line("main.rs", &source, 42).is_err());
}

#[test]
fn patches_exact_bytes_with_an_inline_neighbor_and_crlf() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("main.rs");
    let source = "/* café */ fn healthy() {} fn target() { oops(); } // keep\r\nfn last() {}\r\n";
    let replacement = "fn target() {}";
    fs::write(&path, source).unwrap();

    let column = source.find("oops").unwrap() + 1;
    let slice = slice_at_position(&path, source, 1, column).unwrap();
    assert_eq!((slice.start_line, slice.end_line), (1, 1));
    assert_eq!(slice.text, "fn target() { oops(); }");
    apply_patch(&path, source, &slice, replacement).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "/* café */ fn healthy() {} fn target() {} // keep\r\nfn last() {}\r\n"
    );

    let stale = apply_patch(&path, source, &slice, "fn target() { retry(); }");
    assert!(matches!(stale, Err(PatchError::StaleSource)));
}

#[test]
fn rejects_invalid_utf8_ranges_and_changes_outside_the_slice() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("main.rs");
    let source = "// é\nfn broken() {}\n";
    let mut slice = slice_at_line(&path, source, 2).unwrap();
    let edited = "// ê\nfn broken() {}\n";
    fs::write(&path, edited).unwrap();
    assert!(matches!(
        apply_patch(&path, source, &slice, "fn fixed() {}"),
        Err(PatchError::StaleSource)
    ));

    slice.byte_range.start = source.find('é').unwrap() + 1;
    assert!(matches!(
        apply_patch(&path, source, &slice, "fn fixed() {}"),
        Err(PatchError::InvalidSlice)
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
}
