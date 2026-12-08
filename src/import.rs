#[cfg(feature = "morpheus")]
use crate::morpheus_lemmatize;
use crate::texts::punctuation_type;
use crate::{GlossUuid, Sequence, Text, Word, WordType, get_entity, sanitize_greek};
use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::name::QName;
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

#[cfg(feature = "morpheus")]
use morpheus_sys::morpheus_check;

#[cfg(feature = "morpheus")]
pub fn morpheus_check_unicode(input: &str, morphlib_path: Option<&str>) -> Option<String> {
    let my_string = betacode::converter::revert(input);
    //let morphlib_path = None; //or e.g.: Some("morpheus/dist/stemlib");
    //let morphlib_path = Some("../morpheus-sys/morpheus/dist/stemlib");
    morpheus_check(&my_string, morphlib_path)
}

// // Read an ICU4X data blob statically:
// static ICU_PROVIDER: &[u8] = include_bytes!("../greek_collation_blob.postcard");
// use icu::properties::{CanonicalCombiningClass, props::CanonicalCombiningClassV1Marker};
// use icu_provider::prelude::*;

// // Initialize the provider once (e.g., using once_cell or lazy_static)
// pub fn get_provider()
// -> Arc<impl DataProvider<icu_properties::provider::CanonicalCombiningClassV1Marker>> {
//     let provider = BlobDataProvider::try_new_from_static_blob(ICU_PROVIDER)
//         .expect("Failed to create provider from static blob");
//     Arc::new(provider)
// }
// fn is_combining_char(
//     c: char,
//     provider: &impl DataProvider<CanonicalCombiningClassV1Marker>,
// ) -> bool {
//     // Load the data for Canonical Combining Class
//     let data = provider
//         .load(DataRequest::default())
//         .expect("Failed to load data")
//         .payload;

//     // Get the class for the specific character
//     let ccc = data.get().get_ccc(c);

//     // If CCC is not 0 (NotReordered), it is a combining character
//     ccc != CanonicalCombiningClass::NotReordered
// }

fn is_combining_mark(c: char) -> bool {
    // let provider = get_provider();
    // is_combining_char(c, &*provider)

    unicode_normalization::char::is_combining_mark(c)
}

//whether the source text has a space before and after a punctuation mark:
//None where it can't be known, at the edge of a chunk of text whose whitespace the xml reader trimmed
#[derive(Clone, Copy, Default)]
struct SourceSpacing {
    before: Option<bool>,
    after: Option<bool>,
}

//splits text into words and punctuation; punctuation gets a provisional type, and its spacing in the
//source is recorded so assign_punctuation_types can settle the type once the whole text is read
fn split_words(text: &str, spacing: &mut HashMap<Uuid, SourceSpacing>) -> Vec<Word> {
    let mut words: Vec<Word> = vec![];
    let mut last = 0;

    for (index, matched) in
        text.match_indices(|c: char| !(c.is_alphanumeric() || c == '\'' || is_combining_mark(c)))
    {
        //add words
        if last != index && &text[last..index] != " " {
            words.push(Word {
                uuid: Uuid::new_v4(),
                word: text[last..index].to_string(),
                word_type: WordType::Word,
                gloss_uuid: None,
            });
        }
        //add word separators
        if !matched.chars().all(char::is_whitespace) {
            let uuid = Uuid::new_v4();
            let end = index + matched.len();
            //a neighbouring comma or bracket says nothing about this mark's own spacing
            //(e.g. ἔγωγ’, has no space after the elision only because of the comma)
            let side = |c: Option<char>, uninformative: WordType| match c {
                Some(c) if punctuation_type(&c.to_string()) == uninformative => None,
                c => c.map(char::is_whitespace),
            };
            spacing.insert(
                uuid,
                SourceSpacing {
                    before: side(
                        text[..index].chars().next_back(),
                        WordType::PunctuationSpaceLeft,
                    ),
                    after: side(text[end..].chars().next(), WordType::PunctuationSpaceRight),
                },
            );
            words.push(Word {
                uuid,
                word: matched.to_string(),
                word_type: punctuation_type(matched),
                gloss_uuid: None,
            });
        }
        last = index + matched.len();
    }
    //add last word
    if last < text.len() && &text[last..] != " " {
        words.push(Word {
            uuid: Uuid::new_v4(),
            word: text[last..].to_string(),
            word_type: WordType::Word,
            gloss_uuid: None,
        });
    }

    words
}

fn has_breathing(c: char) -> bool {
    std::iter::once(c)
        .nfd()
        .any(|d| d == '\u{0313}' || d == '\u{0314}')
}

//the type of a punctuation mark whose spacing never varies, e.g. a comma; None for ambiguous marks
fn fixed_punctuation_type(text: &str) -> Option<WordType> {
    match punctuation_type(text) {
        WordType::PunctuationSpaceBoth => None,
        t => Some(t),
    }
}

//the type the source text's spacing shows, when it shows one:
//a space on only one side, or on neither side. spaces on both sides are often just
//sloppy tokenizing (e.g. ποιηταὶ " βαρβάρων), so they decide nothing.
fn type_from_source_spacing(spacing: SourceSpacing) -> Option<WordType> {
    match (spacing.before, spacing.after) {
        (Some(false), Some(false)) => Some(WordType::PunctuationNoSpace),
        (Some(true) | None, Some(false)) => Some(WordType::PunctuationSpaceLeft),
        (Some(false), Some(true) | None) => Some(WordType::PunctuationSpaceRight),
        _ => None,
    }
}

//when neither the mark nor the source spacing decides, judge from the words around the mark
fn punctuation_type_from_context(
    words: &[Word],
    i: usize,
    quote_open: &mut bool,
    crux_open: &mut bool,
) -> WordType {
    let text = words[i].word.as_str();
    let prev = i.checked_sub(1).map(|p| &words[p]);
    let next = words.get(i + 1);
    let is_word = |w: Option<&Word>| w.is_some_and(|w| w.word_type == WordType::Word);
    let first_char = |w: Option<&Word>| w.and_then(|w| w.word.chars().next());
    match text {
        //elided vowels and breathings split off the next word, e.g. ' Ἀχαιοῖς
        "'" | "’" | "\u{0313}" => WordType::PunctuationSpaceLeft,
        //stray marks inside a word
        "◊" | "\u{0342}" => WordType::PunctuationNoSpace,
        "-" => {
            //a word split by a hyphen: the part before can't end in final sigma, and the part
            //after can't start with a breathing (only a word's first letter has one)
            let splits = is_word(prev) && !prev.is_some_and(|p| p.word.ends_with('ς'));
            if splits && next.is_some_and(|n| n.word_type == WordType::VerseLine) {
                //at the end of a verse line (αὐ- / τῷ): attach to the first part
                let after = words.get(i + 2);
                if is_word(after) && first_char(after).is_some_and(|c| !has_breathing(c)) {
                    return WordType::PunctuationSpaceRight;
                }
            }
            if splits
                && is_word(next)
                && first_char(next).is_some_and(|c| c.is_lowercase() && !has_breathing(c))
            {
                return WordType::PunctuationNoSpace; //within a line: τοσαύ-την
            }
            WordType::PunctuationSpaceBoth //a dash
        }
        "\"" => {
            //a breathing split off a capital vowel, e.g. τῇ " Ἡρῃ, is not a quotation mark
            if is_word(prev)
                && is_word(next)
                && first_char(next).is_some_and(|c| c.is_uppercase() && has_breathing(c))
            {
                return WordType::PunctuationSpaceLeft;
            }
            //a quotation closes when one is open, unless it follows a raised dot or colon,
            //which introduce speech
            let introduces =
                prev.is_some_and(|p| matches!(p.word.as_str(), "·" | "\u{0387}" | ":"));
            if *quote_open && !introduces {
                *quote_open = false;
                WordType::PunctuationSpaceRight
            } else {
                *quote_open = true;
                WordType::PunctuationSpaceLeft
            }
        }
        "†" => {
            //cruces usually enclose a corrupt passage, † ἀψαγην †; a lone one marks the next word
            let recent = words[i.saturating_sub(3)..i].iter().any(|w| w.word == "†");
            if recent && *crux_open {
                *crux_open = false;
                WordType::PunctuationSpaceRight
            } else {
                *crux_open = true;
                WordType::PunctuationSpaceLeft
            }
        }
        _ => WordType::PunctuationSpaceBoth,
    }
}

//settle the type of each punctuation mark: marks like commas always take the same type;
//otherwise the source text's spacing decides, and failing that the words around the mark
fn assign_punctuation_types(words: &mut [Word], spacing: &HashMap<Uuid, SourceSpacing>) {
    let mut quote_open = false;
    let mut crux_open = false;
    for i in 0..words.len() {
        if !words[i].word_type.is_punctuation() {
            continue;
        }
        let text = words[i].word.clone();
        let source = spacing.get(&words[i].uuid).copied().unwrap_or_default();
        let word_type = if let Some(t) = fixed_punctuation_type(&text) {
            t
        } else if let Some(t) = type_from_source_spacing(source) {
            //keep quotation marks and cruces paired however their type was decided
            match text.as_str() {
                "\"" => quote_open = t == WordType::PunctuationSpaceLeft,
                "†" => crux_open = t == WordType::PunctuationSpaceLeft,
                _ => (),
            }
            t
        } else {
            punctuation_type_from_context(words, i, &mut quote_open, &mut crux_open)
        };
        words[i].word_type = word_type;
    }
}

//builds a lemmatizer of all previous word/gloss pairs which do not have collisions
pub fn build_lemmatizer(seq: &Sequence) -> HashMap<String, GlossUuid> {
    let mut lemmatizer: HashMap<String, GlossUuid> = HashMap::default();
    let mut duplicates: HashSet<GlossUuid> = HashSet::default();
    //let seq = Sequence::from_xml("");
    for t in &seq.texts {
        for w in &t.words {
            //get,
            // if not exist, insert
            // if exist and same, do nothing
            // if exist and different gloss id, remove original and print the conflict
            //
            if let Some(g) = w.gloss_uuid {
                if let Some(_r) = duplicates.get(&g) {
                    //println!("Another duplicate of {} {} {}", g, w.word, w.uuid);
                    continue;
                }
                if let Some(r) = lemmatizer.get(&w.word) {
                    if *r != g {
                        duplicates.insert(g);
                        //println!("Duplicate of {} {} {}", g, w.word, w.uuid);
                    } else {
                        continue;
                    }
                } else {
                    lemmatizer.insert(w.word.clone(), g);
                }
            }
        }
    }
    lemmatizer
}

#[cfg(feature = "morpheus")]
pub fn get_morpheus_lemma_table(seq: &Sequence) -> HashMap<String, GlossUuid> {
    let mut lemmatizer: HashMap<String, GlossUuid> = HashMap::default();
    for g in &seq.glosses {
        for gloss in &g.gloss {
            if gloss.status > 0 {
                let key = morpheus_lemmatize(&gloss.lemma);
                if let Some(lemma) = key.first() {
                    lemmatizer.insert(lemma.to_string(), gloss.uuid);
                }
            }
        }
    }

    lemmatizer
}

pub fn lemmatize_text<'a, F>(
    text: &'a mut Text,
    lemmatizer: &HashMap<String, GlossUuid>,
    lemmatizer_callback: Option<F>,
) -> &'a Text
where
    F: Fn(&str) -> Vec<String>,
{
    if let Some(lemmatize) = lemmatizer_callback {
        for w in &mut text.words {
            let keys = lemmatize(&w.word);
            if let Some(lemma) = keys.first()
                && let Some(gloss_uuid) = lemmatizer.get(lemma)
            {
                w.gloss_uuid = Some(*gloss_uuid);
            }
        }
    }
    text
}

pub fn import_text(xml_string: &str) -> Result<Text, quick_xml::Error> {
    let mut words: Vec<Word> = Vec::new();
    let mut spacing: HashMap<Uuid, SourceSpacing> = HashMap::default();

    let mut reader = Reader::from_str(xml_string);
    reader.config_mut().trim_text(true); //FIX ME: check docs, do we want true here?
    reader.config_mut().enable_all_checks(true);

    let mut buf = Vec::new();

    let mut found_tei = false;

    let mut in_text = false;

    let mut in_speaker = false;
    let mut in_head = false;
    let mut in_desc = false;
    let mut speaker = String::from("");
    let mut head = String::from("");
    let mut desc = String::from("");

    let mut work_title = String::from("");

    let mut chapter_value: Option<String> = None;
    /*
    TEI: verse lines can either be empty <lb n="5"/>blah OR <l n="5">blah</l>
    see Perseus's Theocritus for <lb/> and Euripides for <l></l>
    */

    loop {
        match reader.read_event_into(&mut buf) {
            // for triggering namespaced events, use this instead:
            // match reader.read_namespaced_event(&mut buf) {
            Ok(Event::Start(ref e)) => {
                // for namespaced:
                // Ok((ref namespace_value, Event::Start(ref e)))
                if b"div" == e.name().as_ref() {
                    let mut subtype = None;
                    let mut n = None;

                    for attrib in e.attributes() {
                        //.next().unwrap().unwrap();
                        if attrib.as_ref().unwrap().key == QName(b"subtype") {
                            subtype = Some(
                                std::str::from_utf8(&attrib.unwrap().value)
                                    .unwrap()
                                    .to_string(),
                            );
                        } else if attrib.as_ref().unwrap().key == QName(b"n") {
                            n = Some(
                                std::str::from_utf8(&attrib.unwrap().value)
                                    .unwrap()
                                    .to_string(),
                            );
                        }
                    }

                    if let Some(subtype_unwraped) = subtype
                        && let Some(n_unwraped) = n
                    {
                        //if found both subtype and n attributes on div
                        match subtype_unwraped.as_str() {
                            "chapter" => chapter_value = Some(n_unwraped),
                            "section" => {
                                let reference = if let Some(chap_unwrapped) = &chapter_value {
                                    Some(format!("{}.{}", chap_unwrapped, n_unwraped))
                                } else {
                                    Some(n_unwraped)
                                };

                                if let Some(ref_value) = reference {
                                    words.push(Word {
                                        uuid: Uuid::new_v4(),
                                        word: ref_value,
                                        word_type: WordType::Section,
                                        gloss_uuid: None,
                                    });
                                }
                            }
                            _ => (),
                        }
                    }
                } else if b"text" == e.name().as_ref() {
                    in_text = true;
                } else if b"speaker" == e.name().as_ref() {
                    in_speaker = true;
                } else if b"head" == e.name().as_ref() {
                    in_head = true;
                } else if b"TEI.2" == e.name().as_ref() || b"TEI" == e.name().as_ref() {
                    found_tei = true;
                } else if b"desc" == e.name().as_ref() {
                    in_desc = true;
                } else if b"p" == e.name().as_ref() {
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: String::from(""),
                        word_type: WordType::ParaWithIndent,
                        gloss_uuid: None,
                    });
                } else if b"l" == e.name().as_ref() {
                    let mut line_num = String::from("");

                    for a in e.attributes() {
                        if a.as_ref().unwrap().key == QName(b"n") {
                            line_num = std::str::from_utf8(&a.unwrap().value).unwrap().to_string();
                        }
                    }
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: line_num.to_string(),
                        word_type: WordType::VerseLine,
                        gloss_uuid: None,
                    });
                }
            }
            // unescape and decode the text event using the reader encoding
            Ok(Event::GeneralRef(ref e)) => {
                let text = get_entity(e.decode().unwrap());

                if in_text && !text.is_empty() {
                    //let seperator = Regex::new(r"([ ,.;]+)").expect("Invalid regex");
                    let clean_string = sanitize_greek(text);
                    words.append(&mut split_words(&clean_string, &mut spacing));
                }
            }
            // unescape and decode the text event using the reader encoding
            Ok(Event::Text(ref e)) => {
                if let Ok(s) = e.decode() {
                    if in_desc {
                        desc.push_str(&s);
                    } else if in_speaker {
                        speaker.push_str(&s);
                    } else if in_head {
                        head.push_str(&s);
                    } else if in_text {
                        //let seperator = Regex::new(r"([ ,.;]+)").expect("Invalid regex");
                        let clean_string = sanitize_greek(&s);
                        words.append(&mut split_words(&clean_string, &mut spacing));
                    }
                }
            }
            Ok(Event::Empty(ref e)) => {
                if b"lb" == e.name().as_ref() {
                    //line beginning
                    let mut line_num = String::from("");

                    for a in e.attributes() {
                        //.next().unwrap().unwrap();
                        if a.as_ref().unwrap().key == QName(b"n") {
                            line_num = std::str::from_utf8(&a.unwrap().value).unwrap().to_string();
                        }
                    }
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: line_num.to_string(),
                        word_type: WordType::VerseLine,
                        gloss_uuid: None,
                    });
                } else if b"pb" == e.name().as_ref() {
                    //page beginning
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: String::from(""),
                        word_type: WordType::PageBreak,
                        gloss_uuid: None,
                    });
                }
            }
            Ok(Event::End(ref e)) => {
                if b"text" == e.name().as_ref() {
                    in_text = false;
                } else if b"speaker" == e.name().as_ref() {
                    in_speaker = false;
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: speaker,
                        word_type: WordType::Speaker,
                        gloss_uuid: None,
                    });
                    speaker = String::from("");
                } else if b"head" == e.name().as_ref() {
                    in_head = false;
                    work_title = head.to_owned();
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: head,
                        word_type: WordType::WorkTitle,
                        gloss_uuid: None,
                    });
                    head = String::from("");
                } else if b"desc" == e.name().as_ref() {
                    in_desc = false;
                    words.push(Word {
                        uuid: Uuid::new_v4(),
                        word: desc,
                        word_type: WordType::Desc,
                        gloss_uuid: None,
                    });
                    desc = String::from("");
                }
            }
            Ok(Event::Eof) => break, // exits the loop when reaching end of file
            Err(e) => {
                words.clear();
                return Err(e);
            } //return empty vec on error //panic!("Error at position {}: {:?}", reader.buffer_position(), e),
            _ => (), // There are several other `Event`s we do not consider here
        }

        // if we don't keep a borrow elsewhere, we can clear the buffer to keep memory usage low
        buf.clear();
    }
    if !found_tei {
        //using this error for now, if doc does not even try to be tei
        return Err(quick_xml::Error::IllFormed(
            quick_xml::errors::IllFormedError::MissingDoctypeName,
        ));
    }

    assign_punctuation_types(&mut words, &spacing);

    Ok(Text {
        text_name: work_title,
        appcrits: None,
        dialect_note: None,
        footnotes: vec![],
        words,
    })
}
