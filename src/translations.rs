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

/// Path and text of every source file, without the parts that only exist in tests.
fn sources() -> Vec<(String, String)> {
    let tests =
        Regex::new(r"(?s)\n#\[cfg\(test\)\]\n(?:#\[[^\n]*\n)*[^\n;]*\{\n.*?\n\}\n").unwrap();
    let mut files = Vec::new();
    source_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    // This file only contains patterns.
    files.retain(|file| file != "src/translations.rs");
    files
        .into_iter()
        .map(|file| {
            let source = tests.replace_all(&read(&file), "\n").into_owned();
            (file, source)
        })
        .collect()
}

/// Every text that is marked for translation, with each file that uses it.
fn marked_texts(sources: &[(String, String)]) -> BTreeSet<(String, String)> {
    let marked = Regex::new(&format!(r"(?:\bgettext|\bN_|\b_)\(\s*{LITERAL}")).unwrap();
    sources
        .iter()
        .flat_map(|(file, source)| {
            marked
                .captures_iter(source)
                .map(|text| (unescape(&text[1]), file.clone()))
        })
        .collect()
}

/// The usable translations. Programs ignore entries that are marked as fuzzy.
fn translations(catalogue: &str) -> BTreeMap<String, String> {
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
    catalogue
        .split("\n\n")
        .filter(|block| {
            !block
                .lines()
                .any(|line| line.starts_with("#,") && line.contains("fuzzy"))
        })
        .filter_map(|block| entry.captures(block))
        .map(|entry| (join(&entry[1]), join(&entry[3])))
        .collect()
}

/// Texts without a translation, or whose translation lost a placeholder and
/// with it the value that belongs there.
fn untranslated(texts: &BTreeSet<(String, String)>, catalogue: &str) -> Vec<(String, String)> {
    let placeholder = Regex::new(r"\{[a-z_]*\}").unwrap();
    let placeholders = |text: &str| -> Vec<String> {
        let mut found: Vec<_> = placeholder
            .find_iter(text)
            .map(|value| value.as_str().to_owned())
            .collect();
        found.sort();
        found
    };
    let german = translations(catalogue);
    texts
        .iter()
        // Translators enter their own names here.
        .filter(|(text, _)| text != "translator-credits")
        .filter(|(text, _)| {
            german.get(text).is_none_or(|translation| {
                translation.is_empty() || placeholders(text) != placeholders(translation)
            })
        })
        .cloned()
        .collect()
}

fn not_extracted(texts: &BTreeSet<(String, String)>, listed: &str) -> BTreeSet<String> {
    let listed: BTreeSet<_> = listed.lines().collect();
    texts
        .iter()
        .map(|(_, file)| file)
        .filter(|file| !listed.contains(file.as_str()))
        .cloned()
        .collect()
}

/// Sentences that a function returns for later translation, but that are not
/// marked. The files that do this also mark such texts with `N_`.
fn unmarked_sentences(sources: &[(String, String)]) -> Vec<(String, String)> {
    let returned =
        Regex::new(r#"(?:=>\s*\{?|\bErr\(|\bok_or\(|\|_\|)\s*"([A-Z][a-z]+ [^"]*)""#).unwrap();
    sources
        .iter()
        .filter(|(_, source)| source.contains("N_(\""))
        .flat_map(|(file, source)| {
            returned
                .captures_iter(source)
                .map(|text| (text[1].to_owned(), file.clone()))
        })
        .collect()
}

#[test]
fn every_text_has_a_german_translation() {
    let sources = sources();
    let texts = marked_texts(&sources);
    assert!(texts.len() > 500, "the pattern no longer finds the texts");
    let missing = untranslated(&texts, &read("po/de.po"));
    assert!(
        missing.is_empty(),
        "missing or wrong in po/de.po: {missing:#?}"
    );
    let unmarked = unmarked_sentences(&sources);
    assert!(unmarked.is_empty(), "not marked: {unmarked:#?}");
    // These forms need more than one translation, which is not checked here.
    for (file, source) in &sources {
        for form in ["ngettext(", "pgettext("] {
            assert!(!source.contains(form), "extend this test for {file}");
        }
    }
}

#[test]
fn every_file_with_texts_is_extracted_for_translators() {
    let missing = not_extracted(&marked_texts(&sources()), &read("po/POTFILES.in"));
    assert!(missing.is_empty(), "missing in po/POTFILES.in: {missing:?}");
}

#[test]
fn incomplete_translations_are_found() {
    let source = |file: &str, text: &str| (file.to_owned(), text.to_owned());
    let sources = [
        source("a.rs", r#"gettext("Shared"); gettext("{count} left")"#),
        source(
            "b.rs",
            r#"gettext("Shared"); N_("Marked text"); match e { A => { "Not marked" } }"#,
        ),
    ];
    let texts = marked_texts(&sources);
    // A file counts even if another file uses the same text.
    assert_eq!(
        not_extracted(&texts, "a.rs\n"),
        BTreeSet::from(["b.rs".to_owned()])
    );
    assert_eq!(
        unmarked_sentences(&sources),
        [("Not marked".to_owned(), "b.rs".to_owned())]
    );

    let complete = "msgid \"Shared\"\nmsgstr \"Gemeinsam\"\n\n\
                    msgid \"Marked text\"\nmsgstr \"\"\n\"Text\"\n\n\
                    msgid \"{count} left\"\nmsgstr \"Noch {count}\"\n";
    assert_eq!(untranslated(&texts, complete), []);
    for (broken, count) in [
        (complete.replace("Gemeinsam", ""), 2),
        (complete.replace("Noch {count}", "Noch einige"), 1),
        (complete.replace("Noch {count}", "Noch {number}"), 1),
        (
            complete.replace("msgid \"Marked", "#, fuzzy\nmsgid \"Marked"),
            1,
        ),
    ] {
        assert_eq!(untranslated(&texts, &broken).len(), count, "{broken}");
    }
}
