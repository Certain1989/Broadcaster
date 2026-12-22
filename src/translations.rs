// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Keeps the translation files complete. A text that is missing from them is
//! not reported anywhere else and simply appears in English.
use regex::{Captures, Regex};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::LazyLock,
};

const LITERAL: &str = r#""((?:[^"\\]|\\(?s:.))*)""#;

fn read(path: &str) -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap()
}

fn unescape(text: &str) -> String {
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\(\n\s*|.)").unwrap());
    ESCAPE
        .replace_all(text, |escape: &Captures<'_>| match &escape[1] {
            "n" => "\n".to_owned(),
            "t" => "\t".to_owned(),
            rest if rest.starts_with('\n') => String::new(),
            other => other.to_owned(),
        })
        .into_owned()
}

fn source_files(directory: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            source_files(&path, found);
        } else if (name.ends_with(".rs") && !name.contains("test")) || name.ends_with(".blp") {
            let relative = path.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap();
            found.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Every text that is marked for translation, with the file that uses it.
fn marked_texts() -> BTreeMap<String, String> {
    let marked = Regex::new(&format!(r"(?:\bgettext|\bN_|\b_)\(\s*{LITERAL}")).unwrap();
    // Modules, functions and other items that exist only in tests.
    let tests =
        Regex::new(r"(?s)\n#\[cfg\(test\)\]\n(?:#\[[^\n]*\n)*[^\n;]*\{\n.*?\n\}\n").unwrap();
    let mut files = Vec::new();
    source_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let mut texts = BTreeMap::new();
    for file in files {
        // This file only contains patterns.
        if file == "src/translations.rs" {
            continue;
        }
        let source = read(&file);
        for text in marked.captures_iter(&tests.replace_all(&source, "\n")) {
            texts.insert(unescape(&text[1]), file.clone());
        }
    }
    texts
}

#[test]
fn every_text_has_a_german_translation() {
    let literal = Regex::new(LITERAL).unwrap();
    let entry = Regex::new(&format!(
        r"(?m)^msgid ((?:{LITERAL}\s*)+)msgstr ((?:{LITERAL}\s*)+)"
    ))
    .unwrap();
    let join = |lines: &str| -> String {
        literal
            .captures_iter(lines)
            .map(|line| unescape(&line[1]))
            .collect()
    };
    let german: BTreeMap<_, _> = entry
        .captures_iter(&read("po/de.po"))
        .map(|entry| (join(&entry[1]), join(&entry[3])))
        .collect();
    let texts = marked_texts();
    assert!(texts.len() > 500, "the pattern no longer finds the texts");
    let missing: Vec<_> = texts
        .iter()
        // Translators enter their own names here.
        .filter(|(text, _)| *text != "translator-credits")
        .filter(|(text, _)| german.get(*text).is_none_or(String::is_empty))
        .collect();
    assert!(missing.is_empty(), "missing in po/de.po: {missing:#?}");

    // A lost placeholder would lose the value that belongs there.
    let placeholder = Regex::new(r"\{[a-z_]*\}").unwrap();
    for text in texts.keys() {
        for value in placeholder.find_iter(text) {
            assert!(german[text].contains(value.as_str()), "{text}");
        }
    }
}

#[test]
fn every_file_with_texts_is_extracted_for_translators() {
    let listed = read("po/POTFILES.in");
    let listed: BTreeSet<_> = listed.lines().collect();
    let missing: BTreeSet<_> = marked_texts()
        .into_values()
        .filter(|file| !listed.contains(file.as_str()))
        .collect();
    assert!(missing.is_empty(), "missing in po/POTFILES.in: {missing:?}");
}
