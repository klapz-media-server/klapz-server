//! What the model is told and how its answer is read back.
//!
//! The lines travel as a JSON array and come back as one, which every model of every provider
//! can be asked for in plain text: no provider's JSON mode, which some lack and `openai`'s
//! limits to objects. The answer is read tolerantly, because models wrap it in code fences, prose or
//! their reasoning however firmly they are told not to.

use klapz_core::language::Language;
use klapz_core::translation::{BatchRequest, TranslationError};

/// Kept low: a translation has one right answer more than it has styles.
pub(crate) const TEMPERATURE: f64 = 0.2;

/// Room for the answer: a translation can run twice the source's length in characters (into
/// German), and a token holds less than a character in some scripts; the margin covers a
/// reasoning model's thinking. Capped where every current model's output limit still is.
pub(crate) fn max_tokens(lines: &[String]) -> u32 {
    const CEILING: u32 = 8_192;
    let characters: usize = lines.iter().map(|line| line.chars().count()).sum();
    u32::try_from(characters.saturating_mul(2).saturating_add(1_024))
        .map_or(CEILING, |tokens| tokens.min(CEILING))
}

pub(crate) fn system_prompt(batch: &BatchRequest<'_>) -> String {
    let from = batch.from.map_or("the source language", Language::name);
    let to = batch.to.name();
    let count = batch.lines.len();
    let work = batch
        .work
        .map(|work| format!("The subtitles are those of {work}.\n"))
        .unwrap_or_default();
    format!(
        "You translate the subtitles of a film or a series from {from} into {to}.\n\
         {work}\
         The user sends a JSON array of {count} subtitle entries, in the order they are shown. \
         Answer with a JSON array of exactly {count} strings, each the translation of the entry \
         at the same position, and nothing else: no comment, no code fence.\n\
         Rules:\n\
         - Never merge, split, reorder or omit entries, even when a sentence runs across \
         several. An entry that needs no translation (a name, a sound, a number) is given back \
         as it is.\n\
         - Keep inline markup exactly as written, around the words it applies to: tags such as \
         <i>, </i>, <b>, </b> and <font color=\"…\">, and overrides such as {{\\an8}}.\n\
         - Keep the line breaks inside an entry, written \\n in the JSON string, placed where \
         they fall naturally in the translation.\n\
         - Translate names only where {to} customarily does.\n\
         - Write natural spoken {to}, in the register of the dialogue, and keep lines as short \
         as a subtitle read at a glance must be.\n"
    )
}

pub(crate) fn user_message(lines: &[String]) -> String {
    serde_json::Value::from(lines).to_string()
}

/// The most `[` an answer is searched from: past that, it is not an answer.
const CANDIDATES: usize = 32;

/// One translation per line of `lines`, from the model's whole answer.
pub(crate) fn parse_answer(
    answer: &str,
    lines: &[String],
) -> Result<Vec<String>, TranslationError> {
    let answer = without_reasoning(answer);
    let mut first_parsed: Option<Vec<String>> = None;
    // The array may follow prose that holds a `[` of its own, and precede prose holding a `]`:
    // each `[` is tried in turn, and the first value it opens is read alone.
    for (start, _) in answer.match_indices('[').take(CANDIDATES) {
        let mut values =
            serde_json::Deserializer::from_str(&answer[start..]).into_iter::<Vec<String>>();
        let Some(Ok(translated)) = values.next() else {
            continue;
        };
        if translated.len() == lines.len() {
            return Ok(restore_breaks(translated, lines));
        }
        first_parsed.get_or_insert(translated);
    }
    match first_parsed {
        Some(translated) => Err(TranslationError::LineCount {
            asked: lines.len(),
            answered: translated.len(),
        }),
        None => Err(TranslationError::Provider(
            "the model's answer holds no JSON array of strings".to_owned(),
        )),
    }
}

/// The answer without the `<think>` block some open models (`DeepSeek` R1, Qwen) write into
/// their content.
fn without_reasoning(answer: &str) -> &str {
    match answer.rfind("</think>") {
        Some(end) => &answer[end + "</think>".len()..],
        None => answer,
    }
}

/// A model that escaped its line breaks twice writes `\n` as two characters. Turned back into a
/// break, unless the source itself held those two characters: ASS's soft break is spelled so.
fn restore_breaks(translated: Vec<String>, lines: &[String]) -> Vec<String> {
    translated
        .into_iter()
        .zip(lines)
        .map(|(translation, source)| {
            let translation = translation.replace("\r\n", "\n");
            if translation.contains("\\n") && !source.contains("\\n") {
                translation.replace("\\n", "\n")
            } else {
                translation
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use klapz_core::translation::language_of_code;

    fn lines(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|&text| text.to_owned()).collect()
    }

    #[test]
    fn the_prompt_names_both_languages_the_count_and_the_work() {
        let source = lines(&["<i>Hello</i>", "{\\an8}Up there"]);
        let batch = BatchRequest {
            from: language_of_code("en"),
            to: language_of_code("fr").unwrap(),
            lines: &source,
            work: Some("Heat (1995)"),
        };
        let prompt = system_prompt(&batch);
        assert!(prompt.contains("from English into French"));
        assert!(prompt.contains("exactly 2 strings"));
        assert!(prompt.contains("those of Heat (1995)"));
        assert!(
            prompt.contains("{\\an8}"),
            "the override is shown as written: {prompt}"
        );

        let unknown = BatchRequest {
            from: None,
            work: None,
            ..batch
        };
        let prompt = system_prompt(&unknown);
        assert!(prompt.contains("from the source language into French"));
        assert!(!prompt.contains("those of"));
    }

    #[test]
    fn the_lines_travel_as_a_json_array_with_their_breaks_escaped() {
        let source = lines(&["Line one\nline two", "Say \"hi\""]);
        assert_eq!(
            user_message(&source),
            r#"["Line one\nline two","Say \"hi\""]"#
        );
    }

    #[test]
    fn room_for_the_answer_grows_with_the_lines_up_to_a_ceiling() {
        assert_eq!(max_tokens(&lines(&["abc"])), 1_030);
        assert_eq!(max_tokens(&lines(&[&"x".repeat(10_000)])), 8_192);
    }

    #[test]
    fn reads_an_answer_in_fences_or_prose() {
        let source = lines(&["Hello", "Bye"]);
        let expected = lines(&["Bonjour", "Au revoir"]);
        assert_eq!(
            parse_answer(r#"["Bonjour","Au revoir"]"#, &source).unwrap(),
            expected
        );
        assert_eq!(
            parse_answer("```json\n[\"Bonjour\", \"Au revoir\"]\n```", &source).unwrap(),
            expected
        );
        assert_eq!(
            parse_answer(
                "Here [as asked] are the lines:\n[\"Bonjour\", \"Au revoir\"]\nHope [this] helps.",
                &source
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            parse_answer(
                "<think>Maybe [\"x\", \"y\"]?</think>\n[\"Bonjour\",\"Au revoir\"]",
                &source
            )
            .unwrap(),
            expected
        );
        assert_eq!(
            parse_answer(r#"{"translations": ["Bonjour", "Au revoir"]}"#, &source).unwrap(),
            expected
        );
    }

    #[test]
    fn a_wrong_count_is_reported_as_such() {
        let source = lines(&["Hello", "Bye"]);
        assert!(matches!(
            parse_answer(r#"["Bonjour au revoir"]"#, &source),
            Err(TranslationError::LineCount {
                asked: 2,
                answered: 1
            })
        ));
        assert!(matches!(
            parse_answer("Sorry, I cannot help with that.", &source),
            Err(TranslationError::Provider(_))
        ));
    }

    #[test]
    fn a_doubly_escaped_break_is_a_break_unless_the_source_spelled_it() {
        let source = lines(&["One\ntwo", "Soft\\nbreak"]);
        let answer = r#"["Un\\ndeux", "Douce\\ncoupure"]"#;
        assert_eq!(
            parse_answer(answer, &source).unwrap(),
            lines(&["Un\ndeux", "Douce\\ncoupure"])
        );
    }
}
