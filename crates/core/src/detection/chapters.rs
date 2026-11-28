//! Intros and credits a file's chapters name: `Intro`, `Opening`, `Générique de début`, `End
//! Credits`, `Abspann`, `エンディング`…
//!
//! The reference does not read chapter titles for its markers; this is ours. Titles are written
//! in any language and in many ways, so a title is read as words: folded (case and accents),
//! split at punctuation, between a lower-case and an upper-case letter (`OpenCreditStart`) and
//! between letters and digits (`OP1`). A leading number (`4. Title Sequence`, `Chapter 5 -
//! Credits`) and a trailing one (`Opening 2`) are dropped, then what is left must be one of the
//! names below, whole: `Introduction to the case` names nothing, nor does `Post-credits scene`.
//!
//! Some titles mark where something starts or ends rather than name it, and the chapter then
//! runs from that point to the next: `Intro Start` is the intro, `Intro End` and `Credits End`
//! what follows it. A title of several parts (`Opening Credits, Title Sequence`, `Générique
//! (fin) - Ending`) names something when all its parts name the same thing.
//!
//! The 47,294 distinct chapter titles of the reference's library are what the names were drawn
//! from; their most common are `Credits` (14,712 chapters), `Intro` (12,004), `End Credits`
//! (9,108), `Opening`, `Ending`, `Title Sequence`, `Générique de fin` and `Générique de début`.

use super::{DetectionKind, Span};
use crate::search::fold;

/// An intro this long at least, and at most.
const MIN_INTRO_MS: i64 = 5_000;
const MAX_INTRO_MS: i64 = 300_000;

/// Credits this long at least: a `Fin` card of a few seconds is not them.
const MIN_CREDITS_MS: i64 = 10_000;

/// Credits ending this close to the end run to it.
const FINAL_WITHIN_MS: i64 = 10_000;

/// Chapters this close to each other are one.
const ADJACENT_MS: i64 = 1_000;

/// Names of an intro, as folded words.
const INTRO: &[&str] = &[
    "intro",
    "introduction",
    "opening",
    "op",
    "opening credits",
    "opening credit",
    "open credits",
    "open credit",
    "opening titles",
    "opening title",
    "opening sequence",
    "opening theme",
    "opening song",
    "title sequence",
    "titles sequence",
    "main title",
    "main titles",
    "main title sequence",
    "theme song",
    // French.
    "generique de debut",
    "generique debut",
    "generique d ouverture",
    "generique ouverture",
    "generique d introduction",
    // German, Dutch, Scandinavian.
    "vorspann",
    "titelsequenz",
    "begintitels",
    "openingstitels",
    "fortexter",
    "vinjett",
    // Italian, Spanish, Portuguese.
    "sigla iniziale",
    "sigla di apertura",
    "sigla d apertura",
    "sigla de apertura",
    "titoli di testa",
    "apertura",
    "abertura",
    "cabecera",
    "creditos iniciales",
    "creditos de apertura",
    "creditos iniciais",
    // Polish, Russian.
    "czolowka",
    "заставка",
    "вступление",
    "опенинг",
    // Japanese, Chinese, Korean.
    "オープニング",
    "片头",
    "片頭",
    "오프닝",
];

/// Names of credits.
const CREDITS: &[&str] = &[
    "end credits",
    "end credit",
    "endcredits",
    "ending credits",
    "ending credit",
    "closing credits",
    "closing credit",
    "end titles",
    "end title",
    "closing titles",
    "ending",
    "ending theme",
    "ending song",
    "ed",
    "outro",
    // French.
    "generique de fin",
    "generique fin",
    "generique final",
    "generique de cloture",
    "fin",
    // German, Dutch, Scandinavian.
    "abspann",
    "nachspann",
    "aftiteling",
    "eindtitels",
    "eindgeneriek",
    "eftertexter",
    "rulletekster",
    "lopputekstit",
    // Italian, Spanish, Portuguese.
    "titoli di coda",
    "sigla finale",
    "sigla di chiusura",
    "sigla de cierre",
    "creditos finales",
    "creditos finais",
    "creditos de cierre",
    "titulos de credito",
    // Polish, Czech, Russian.
    "napisy koncowe",
    "zaverecne titulky",
    "титры",
    "финальные титры",
    "конечные титры",
    "эндинг",
    // Japanese, Chinese, Korean.
    "エンディング",
    "片尾",
    "엔딩",
];

/// Names of either, told apart by where the chapter sits: `Credits`, `Générique`.
const EITHER: &[&str] = &[
    "credits",
    "credit",
    "generique",
    "sigla",
    "creditos",
    "titulky",
    "napisy",
];

/// Words before a name saying the chapter starts it, or what follows it.
const STARTS_BEFORE: &[&str] = &[
    "start of",
    "beginning of",
    "first frame of",
    "debut du",
    "start",
    "begin",
];
const ENDS_BEFORE: &[&str] = &["end of", "fin du", "after", "end"];

/// Words after a name.
const STARTS_AFTER: &[&str] = &["start", "starts", "starting", "begin", "begins", "in"];
const ENDS_AFTER: &[&str] = &["end", "ends", "ended", "out", "over", "done"];

/// Articles a name may come with.
const ARTICLES: &[&str] = &[
    "the", "le", "la", "les", "l", "der", "die", "das", "el", "il",
];

/// A chapter, as storage keeps it: its title as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitledChapter {
    pub title: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// What a title names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    Intro,
    Credits,
    /// Either, by where it sits.
    Either,
    /// What follows one: `Intro End`.
    After,
}

/// What a file's chapters name: its intro, and its credits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChapterMarkers {
    pub intro: Option<Span>,
    pub credits: Vec<Span>,
}

impl ChapterMarkers {
    /// What the chapters found of `kind`, `None` when they name none.
    pub fn of(&self, kind: DetectionKind) -> Option<Vec<Span>> {
        match kind {
            DetectionKind::Intros => self.intro.map(|intro| vec![intro]),
            DetectionKind::Credits => (!self.credits.is_empty()).then(|| self.credits.clone()),
        }
    }
}

/// The intro and credits `chapters` name in a file of `duration_ms`: an intro in its first
/// half, credits in its second, adjacent chapters naming the same one joined.
pub fn markers(chapters: &[TitledChapter], duration_ms: i64) -> ChapterMarkers {
    let half = duration_ms / 2;
    let mut intros: Vec<(i64, i64)> = Vec::new();
    let mut credits: Vec<(i64, i64)> = Vec::new();
    let mut ordered: Vec<&TitledChapter> = chapters.iter().collect();
    ordered.sort_by_key(|chapter| chapter.start_ms);
    for chapter in ordered {
        let (start, end) = (chapter.start_ms, chapter.end_ms.min(duration_ms));
        if end <= start {
            continue;
        }
        let spans = match named(&chapter.title) {
            Some(Named::Intro | Named::Either) if start < half => &mut intros,
            Some(Named::Credits | Named::Either) if start >= half => &mut credits,
            _ => continue,
        };
        match spans.last_mut() {
            Some(last) if start - last.1 <= ADJACENT_MS => last.1 = last.1.max(end),
            _ => spans.push((start, end)),
        }
    }
    ChapterMarkers {
        intro: intros
            .into_iter()
            .find(|(start, end)| (MIN_INTRO_MS..=MAX_INTRO_MS).contains(&(end - start)))
            .map(|(start_ms, end_ms)| Span {
                start_ms,
                end_ms,
                is_final: false,
            }),
        credits: credits
            .into_iter()
            .filter(|(start, end)| end - start >= MIN_CREDITS_MS)
            .map(|(start_ms, end)| {
                let is_final = end >= duration_ms - FINAL_WITHIN_MS;
                Span {
                    start_ms,
                    end_ms: if is_final { duration_ms } else { end },
                    is_final,
                }
            })
            .collect(),
    }
}

/// What a whole title names: every part the same thing.
fn named(title: &str) -> Option<Named> {
    let mut found = None;
    for part in parts(title) {
        let mut words: Vec<&str> = part.iter().map(String::as_str).collect();
        strip_numbers(&mut words);
        if words.is_empty() {
            // `Chapter 5` in `Chapter 5 - Credits`.
            continue;
        }
        let named = named_part(&words)?;
        found = match (found, named) {
            (None, named) => Some(named),
            (Some(Named::After), _) | (_, Named::After) => return None,
            (Some(Named::Either), named) | (Some(named), Named::Either) => Some(named),
            (Some(earlier), named) if earlier == named => Some(named),
            _ => return None,
        };
    }
    found
}

/// What one part names, its words folded and its numbers dropped.
fn named_part(words: &[&str]) -> Option<Named> {
    if let Some(named) = name(words) {
        return Some(named);
    }
    for (before, after, marks) in [
        (STARTS_BEFORE, &[][..], false),
        (ENDS_BEFORE, &[][..], true),
        (&[][..], STARTS_AFTER, false),
        (&[][..], ENDS_AFTER, true),
    ] {
        let rest = strip(words, before, after);
        if let Some(named) = rest.and_then(|mut rest| {
            strip_numbers(&mut rest);
            name(&rest)
        }) {
            return Some(if marks { Named::After } else { named });
        }
    }
    None
}

fn name(words: &[&str]) -> Option<Named> {
    let words = match words.split_first() {
        Some((first, rest)) if ARTICLES.contains(first) && !rest.is_empty() => rest,
        _ => words,
    };
    let joined = words.join(" ");
    // Folded as the title is: `グ` loses its voicing mark, a Hangul syllable becomes letters.
    let names = |names: &[&str]| names.iter().any(|name| fold(name) == joined);
    if names(INTRO) {
        Some(Named::Intro)
    } else if names(CREDITS) {
        Some(Named::Credits)
    } else if names(EITHER) {
        Some(Named::Either)
    } else {
        None
    }
}

/// `words` without a leading phrase of `before` or a trailing one of `after`.
fn strip<'a>(words: &[&'a str], before: &[&str], after: &[&str]) -> Option<Vec<&'a str>> {
    for phrase in before {
        let phrase: Vec<&str> = phrase.split(' ').collect();
        if words.len() > phrase.len() && words.starts_with(&phrase) {
            return Some(words[phrase.len()..].to_vec());
        }
    }
    for word in after {
        if words.len() > 1 && words.last() == Some(word) {
            return Some(words[..words.len() - 1].to_vec());
        }
    }
    None
}

/// Drops a leading `4.` or `Chapter 5`, and a trailing `2`: perhaps every word.
fn strip_numbers(words: &mut Vec<&str>) {
    const CHAPTER: &[&str] = &[
        "chapter",
        "chapitre",
        "kapitel",
        "capitulo",
        "capitolo",
        "hoofdstuk",
    ];
    let numbered = |word: &str| word.chars().all(|character| character.is_ascii_digit());
    let leading = match words.as_slice() {
        [chapter, number, ..] if CHAPTER.contains(chapter) && numbered(number) => 2,
        [number, ..] if numbered(number) => 1,
        _ => 0,
    };
    words.drain(..leading);
    while words.len() > 1 && words.last().is_some_and(|word| numbered(word)) {
        words.pop();
    }
}

/// A title's parts, each as folded words: `,`, `/`, `|`, `;`, `+`, `&` and a dash between
/// spaces separate parts, any other punctuation words.
fn parts(title: &str) -> Vec<Vec<String>> {
    let mut parts = vec![Vec::new()];
    let mut word = String::new();
    let mut previous: Option<char> = None;
    let mut characters = title.chars().peekable();
    while let Some(character) = characters.next() {
        let spaced_dash = matches!(character, '-' | '–' | '—')
            && previous.is_some_and(char::is_whitespace)
            && characters.peek().is_some_and(|next| next.is_whitespace());
        let ends_part = spaced_dash || matches!(character, ',' | '/' | '|' | ';' | '+' | '&');
        if ends_part || !character.is_alphanumeric() {
            push_word(&mut parts, &mut word);
            if ends_part {
                parts.push(Vec::new());
            }
        } else {
            let splits = previous.is_some_and(|previous| {
                (previous.is_lowercase() && character.is_uppercase())
                    || (previous.is_alphabetic() && character.is_ascii_digit())
                    || (previous.is_ascii_digit() && character.is_alphabetic())
            });
            if splits {
                push_word(&mut parts, &mut word);
            }
            word.push(character);
        }
        previous = Some(character);
    }
    push_word(&mut parts, &mut word);
    parts.retain(|part| !part.is_empty());
    parts
}

fn push_word(parts: &mut [Vec<String>], word: &mut String) {
    if !word.is_empty() {
        if let Some(part) = parts.last_mut() {
            part.push(fold(word));
        }
        word.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chapter(title: &str, start_s: i64, end_s: i64) -> TitledChapter {
        TitledChapter {
            title: title.to_owned(),
            start_ms: start_s * 1000,
            end_ms: end_s * 1000,
        }
    }

    fn span(start_s: i64, end_s: i64, is_final: bool) -> Span {
        Span {
            start_ms: start_s * 1000,
            end_ms: end_s * 1000,
            is_final,
        }
    }

    #[test]
    fn titles_of_the_reference_library_name_an_intro_or_credits_in_any_language() {
        for title in [
            "Intro",
            "Opening",
            "OP",
            "OP1",
            "Opening 2",
            "Title Sequence",
            "4. Title sequence",
            "Introduction",
            "Générique de début",
            "Générique (debut) - Opening",
            "Opening Credits, Title Sequence",
            "Main Titles",
            "Vorspann",
            "Intro Start",
            "Start Intro",
            "Open Credit Start",
            "OpenCreditStart",
            "GénériqueDebut (In)",
            "オープニング",
            "오프닝",
        ] {
            assert_eq!(named(title), Some(Named::Intro), "{title}");
        }
        for title in [
            "End Credits",
            "30. End credits",
            "End credits.",
            "Ending",
            "ED",
            "ED 3",
            "Outro",
            "End Titles",
            "Closing Credits",
            "Générique de fin",
            "8. Générique de fin",
            "Générique (fin) - Ending",
            "GénériqueFin (In)",
            "Abspann",
            "13. Abspann",
            "Ending Start",
            "First frame of end credits",
            "Titoli di coda",
            "Créditos finales",
            "エンディング",
        ] {
            assert_eq!(named(title), Some(Named::Credits), "{title}");
        }
        for title in [
            "Credits",
            "Chapter 5 - Credits",
            "Générique",
            "Credits Start",
            "Credits starting",
        ] {
            assert_eq!(named(title), Some(Named::Either), "{title}");
        }
    }

    #[test]
    fn what_follows_a_marker_or_merely_mentions_one_names_nothing() {
        for title in [
            "Intro End",
            "End Intro",
            "End of intro",
            "Ending End",
            "Credits End",
            "GénériqueFin (Out)",
            "Open Credit End",
        ] {
            assert_eq!(named(title), Some(Named::After), "{title}");
        }
        for title in [
            "Introduction to the case",
            "Post-credits scene",
            "Happy ending",
            "Recap",
            "Previously On",
            "Studio Logo",
            "Studio Logo, Title Sequence",
            "Epilogue/End credits",
            "End credits, Next On",
            "Roads? (Credits)",
            "Prochain épisode - Next episode",
            "Chapter 3",
            "End",
            "Intro Start, Intro End",
            "Titre - Title",
        ] {
            assert!(
                matches!(named(title), None | Some(Named::After)),
                "{title}: {:?}",
                named(title)
            );
        }
    }

    #[test]
    fn an_episodes_chapters_give_its_intro_and_final_credits() {
        let chapters = [
            chapter("Previously On", 0, 40),
            chapter("Opening", 40, 130),
            chapter("Chapter 3", 130, 1300),
            chapter("Ending", 1300, 1390),
            chapter("Preview", 1390, 1420),
        ];
        assert_eq!(
            markers(&chapters, 1_420_000),
            ChapterMarkers {
                intro: Some(span(40, 130, false)),
                credits: vec![span(1300, 1390, false)],
            }
        );
        let chapters = [
            chapter("Chapter 1", 0, 60),
            chapter("Intro Start", 60, 120),
            chapter("Intro End", 120, 2400),
            chapter("Credits", 2400, 2455),
        ];
        assert_eq!(
            markers(&chapters, 2_460_000),
            ChapterMarkers {
                intro: Some(span(60, 120, false)),
                credits: vec![span(2400, 2460, true)],
            }
        );
    }

    #[test]
    fn a_chapter_out_of_place_or_of_the_wrong_length_names_nothing() {
        let chapters = [
            // Credits at the start of a film are its opening credits.
            chapter("Credits", 0, 180),
            chapter("Intro", 3000, 3060),
            chapter("Story", 180, 3000),
            chapter("Fin", 5990, 5995),
            chapter("Outro", 6000, 6000),
        ];
        assert_eq!(
            markers(&chapters, 6_000_000),
            ChapterMarkers {
                intro: Some(span(0, 180, false)),
                credits: Vec::new(),
            }
        );
        let too_long = [chapter("Intro", 0, 900)];
        assert_eq!(markers(&too_long, 2_400_000).intro, None);
    }

    #[test]
    fn adjacent_credits_chapters_are_one() {
        let chapters = [
            chapter("Credits", 5400, 5700),
            chapter("End Credits", 5700, 5980),
        ];
        assert_eq!(
            markers(&chapters, 5_980_000).credits,
            vec![span(5400, 5980, true)]
        );
    }
}
