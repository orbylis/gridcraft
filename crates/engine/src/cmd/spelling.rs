//! Spelling: checks text cells against the system word list (`/usr/share/dict/words` on macOS
//! and Linux; nothing is bundled) plus a user dictionary kept in the engine preferences.

use std::collections::HashSet;
use std::sync::OnceLock;

use gridcraft_core::{RangeRef, Value};
use gridcraft_model::{CellRuns, Run};
use serde_json::{Value as Json, json};

use super::{CommandSpec, EngineError, Result, Session, bad, bool_param, cell_param, cmd, edit, has_doc, ok, str_param, target_range, target_sheet};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "review.spelling", "Spelling", ["Review", "Proofing"], Some("F7"), "{range?, sheet?} → misspelled words with cells and suggestions", has_doc, spelling),
        cmd!(noundo "review.addToDictionary", "Add to Dictionary", [], None, "{word}", has_doc, add_word),
        cmd!("review.changeSpelling", "Change", [], None, "{cell, word, to, all?: bool}", has_doc, change),
        cmd!(
            "review.replaceWord",
            "Replace Word",
            [],
            None,
            "{word, with, cell?, sheet?} → replaces the first whole-word match in a text cell, keeping its rich text",
            has_doc,
            replace_word
        ),
        cmd!(query "review.thesaurus", "Thesaurus", ["Review", "Proofing"], None, "{word} → related words (words sharing the stem in the dictionary)", has_doc, thesaurus),
    ]
}

fn dictionary() -> &'static HashSet<String> {
    static DICT: OnceLock<HashSet<String>> = OnceLock::new();
    DICT.get_or_init(|| {
        #[cfg(target_arch = "wasm32")]
        {
            HashSet::new()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut set = HashSet::new();
            for path in ["/usr/share/dict/words", "/usr/share/dict/american-english", "/usr/share/dict/british-english"] {
                if let Ok(text) = std::fs::read_to_string(path) {
                    for w in text.lines().take(2_000_000) {
                        set.insert(w.trim().to_lowercase());
                    }
                    break;
                }
            }
            set
        }
    })
}

fn known(s: &Session, w: &str) -> bool {
    let l = w.to_lowercase();
    let dict = dictionary();
    if dict.contains(&l) || s.prefs.user_dictionary.iter().any(|u| u.eq_ignore_ascii_case(w)) {
        return true;
    }
    // Simple inflections the list doesn't spell out.
    for suf in ["s", "es", "ed", "ing", "ly", "er", "ers", "'s"] {
        if let Some(stem) = l.strip_suffix(suf)
            && stem.len() > 2
            && (dict.contains(stem) || dict.contains(&format!("{stem}e")))
        {
            return true;
        }
    }
    if let Some(stem) = l.strip_suffix("ies")
        && dict.contains(&format!("{stem}y"))
    {
        return true;
    }
    false
}

/// Longest word we generate suggestions for. Candidate text grows with the square of the word length, so longer
/// tokens (no real word is this long) get no suggestions instead of an unbounded allocation.
const MAX_SUGGEST_LEN: usize = 64;

fn edits1(w: &str) -> Vec<String> {
    if w.chars().count() > MAX_SUGGEST_LEN {
        return Vec::new();
    }
    let chars: Vec<char> = w.chars().collect();
    let mut out = Vec::new();
    let letters = "abcdefghijklmnopqrstuvwxyz";
    for i in 0..=chars.len() {
        if i < chars.len() {
            let mut d = chars.clone();
            d.remove(i);
            out.push(d.iter().collect());
            if i + 1 < chars.len() {
                let mut t = chars.clone();
                t.swap(i, i + 1);
                out.push(t.iter().collect());
            }
            for c in letters.chars() {
                let mut r = chars.clone();
                r[i] = c;
                out.push(r.iter().collect());
            }
        }
        for c in letters.chars() {
            let mut ins = chars.clone();
            ins.insert(i, c);
            out.push(ins.iter().collect());
        }
    }
    out
}

fn suggestions(w: &str) -> Vec<String> {
    let dict = dictionary();
    let l = w.to_lowercase();
    let mut out: Vec<String> = edits1(&l).into_iter().filter(|c| dict.contains(c)).collect();
    out.sort();
    out.dedup();
    out.truncate(6);
    // Keep the original capitalisation.
    let cap = w.chars().next().is_some_and(char::is_uppercase);
    out.into_iter()
        .map(|s| {
            if cap {
                let mut c = s.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or(s)
            } else {
                s
            }
        })
        .collect()
}

fn spelling(s: &mut Session, p: &Json) -> Result<Json> {
    if dictionary().is_empty() {
        return Err(EngineError::Other("No dictionary is available on this system (GridCraft uses the system word list).".into()));
    }
    let si = target_sheet(s, p)?;
    let d = s.doc()?;
    let sh = d.wb.sheet(si).ok_or(EngineError::NoDocument)?;
    let scope = match str_param(p, "range") {
        Some(_) => target_range(s, p)?,
        None => sh.used_range().unwrap_or(RangeRef::cell(d.selection.active)),
    };
    let mut issues = Vec::new();
    for (c, cell) in sh.cells.iter_range(scope) {
        if cell.formula.is_some() {
            continue;
        }
        let Value::Text(t) = &cell.value else { continue };
        for w in t.split(|ch: char| !(ch.is_alphabetic() || ch == '\'')) {
            let w = w.trim_matches('\'');
            if w.chars().count() < 2 || w.chars().all(char::is_uppercase) || !w.is_ascii() {
                continue;
            }
            if !known(s, w) {
                issues.push(json!({"cell": c.a1(), "word": w, "suggestions": suggestions(w)}));
            }
        }
        if issues.len() >= 500 {
            break;
        }
    }
    Ok(json!({"issues": issues, "done": issues.is_empty()}))
}

fn add_word(s: &mut Session, p: &Json) -> Result<Json> {
    let w = str_param(p, "word").ok_or_else(|| bad("review.addToDictionary", "missing `word`"))?.to_string();
    if !s.prefs.user_dictionary.iter().any(|u| u.eq_ignore_ascii_case(&w)) {
        s.prefs.user_dictionary.push(w);
    }
    ok()
}

fn change(s: &mut Session, p: &Json) -> Result<Json> {
    let word = str_param(p, "word").ok_or_else(|| bad("review.changeSpelling", "missing `word`"))?.to_string();
    let to = str_param(p, "to").ok_or_else(|| bad("review.changeSpelling", "missing `to`"))?.to_string();
    if bool_param(p, "all").unwrap_or(false) {
        return s.execute("edit.replace", json!({"what": word, "with": to, "matchCase": true, "all": true}));
    }
    let c = cell_param(s, p, "cell")?.ok_or_else(|| bad("review.changeSpelling", "missing `cell`"))?;
    let text = s.doc()?.wb.active().and_then(|sh| sh.cell(c)).map(|x| x.input_text()).unwrap_or_default();
    s.execute("cell.set", json!({"cell": c.a1(), "input": text.replacen(&word, &to, 1)}))
}

/// The byte range of the first whole-word `word` in `text`.
fn word_range(text: &str, word: &str) -> Option<(usize, usize)> {
    let part = |c: char| c.is_alphanumeric() || c == '\'';
    text.match_indices(word).map(|(at, found)| (at, at + found.len())).find(|&(a, b)| {
        !text.get(..a).and_then(|t| t.chars().next_back()).is_some_and(part) && !text.get(b..).and_then(|t| t.chars().next()).is_some_and(part)
    })
}

/// The runs after bytes `a..b` of the text became `len` bytes: the run the match starts in takes the new text.
fn runs_after_replace(runs: &CellRuns, a: usize, b: usize, len: usize) -> CellRuns {
    let moved = |at: usize| {
        if at <= a {
            at
        } else if at >= b {
            at - (b - a) + len
        } else {
            a + len
        }
    };
    let runs = runs
        .runs
        .iter()
        .filter_map(|r| {
            let (from, to) = (r.start as usize, r.start as usize + r.len as usize);
            let (from, to) = (moved(from), moved(to));
            (to > from).then(|| Run { start: from as u32, len: (to - from) as u32, font: r.font.clone() })
        })
        .collect();
    CellRuns { runs }
}

fn replace_word(s: &mut Session, p: &Json) -> Result<Json> {
    let fail = |m: &str| bad("review.replaceWord", m);
    let word = str_param(p, "word").filter(|w| !w.is_empty()).ok_or_else(|| fail("missing `word`"))?.to_string();
    let with = str_param(p, "with").ok_or_else(|| fail("missing `with`"))?.to_string();
    let sheet = target_sheet(s, p)?;
    let c = match cell_param(s, p, "cell")? {
        Some(c) => c,
        None => s.doc()?.selection.active,
    };
    if let Some(message) = s.locked_cell_message(sheet, c) {
        return Err(EngineError::Other(message));
    }
    let sh = s.doc()?.wb.sheet(sheet).ok_or_else(|| fail("no such sheet"))?;
    let cell = sh.cell(c).filter(|x| x.formula.is_none()).ok_or_else(|| fail("the cell holds no text"))?;
    let Value::Text(text) = &cell.value else { return Err(fail("the cell holds no text")) };
    let (a, b) = word_range(text, &word).ok_or_else(|| fail("the word is not in the cell"))?;
    let new = format!("{}{with}{}", &text[..a], &text[b..]);
    let runs = sh.cell_runs.get(&c).filter(|r| r.valid_for(text)).map(|r| runs_after_replace(r, a, b, with.len()));
    edit(s, |cx| {
        let sh = cx.sheet_mut(sheet)?;
        sh.set_value(c, Value::text(new.as_str()));
        if let Some(runs) = runs.filter(|r| r.valid_for(&new)) {
            sh.cell_runs.insert(c, runs);
        }
        cx.fit_rows.push((sheet, c.row));
        ok()
    })
}

fn thesaurus(_: &mut Session, p: &Json) -> Result<Json> {
    let w = str_param(p, "word").unwrap_or("").to_lowercase();
    if w.len() < 3 {
        return Ok(json!([]));
    }
    let stem: String = w.chars().take(w.chars().count().saturating_sub(2).max(3)).collect();
    let mut related: Vec<&String> = dictionary().iter().filter(|d| d.starts_with(&stem) && **d != w && d.len() <= w.len() + 4).collect();
    related.sort();
    related.truncate(20);
    Ok(json!(related))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_model::RunFont;

    #[test]
    fn replace_word_keeps_runs_and_undoes() {
        let mut s = Session::new();
        s.execute("file.new", json!({})).unwrap();
        s.execute("cell.set", json!({"cell": "A1", "input": "a happy day, unhappy no"})).unwrap();
        let bold = RunFont { bold: Some(true), ..RunFont::default() };
        let runs = CellRuns {
            runs: vec![
                Run { start: 0, len: 2, font: RunFont::default() },
                Run { start: 2, len: 5, font: bold },
                Run { start: 7, len: 16, font: RunFont::default() },
            ],
        };
        let c = gridcraft_core::CellRef::parse("A1").unwrap();
        edit(&mut s, |cx| {
            cx.sheet_mut(0)?.cell_runs.insert(c, runs.clone());
            ok()
        })
        .unwrap();
        s.execute("review.replaceWord", json!({"cell": "A1", "word": "happy", "with": "cheerful"})).unwrap();
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert_eq!(sh.cell(c).unwrap().value, Value::text("a cheerful day, unhappy no"));
        let after = &sh.cell_runs[&c];
        assert_eq!(after.runs.iter().map(|r| (r.start, r.len, r.font.bold)).collect::<Vec<_>>(), [(0, 2, None), (2, 8, Some(true)), (10, 16, None)]);
        s.execute("edit.undo", json!({})).unwrap();
        let sh = s.doc().unwrap().wb.sheet(0).unwrap();
        assert_eq!(sh.cell(c).unwrap().value, Value::text("a happy day, unhappy no"));
        assert_eq!(sh.cell_runs[&c], runs);
    }

    #[test]
    fn replace_word_refuses_formulas_numbers_and_absent_words() {
        let mut s = Session::new();
        s.execute("file.new", json!({})).unwrap();
        s.execute("cell.set", json!({"cell": "A1", "input": "=\"happy\""})).unwrap();
        s.execute("cell.set", json!({"cell": "A2", "input": "5"})).unwrap();
        s.execute("cell.set", json!({"cell": "A3", "input": "unhappy"})).unwrap();
        for cell in ["A1", "A2", "A3", "A4"] {
            assert!(s.execute("review.replaceWord", json!({"cell": cell, "word": "happy", "with": "glad"})).is_err(), "{cell}");
        }
    }

    #[test]
    fn edits1_is_capped_for_very_long_words() {
        assert_eq!(edits1("helo").len(), 54 * 4 + 25);
        assert_eq!(edits1(&"a".repeat(MAX_SUGGEST_LEN)).len(), 54 * MAX_SUGGEST_LEN + 25);
        assert!(edits1(&"a".repeat(MAX_SUGGEST_LEN + 1)).is_empty());
        assert!(edits1(&"a".repeat(1_000_000)).is_empty());
    }
}
