#[allow(dead_code)]
pub mod exportfodt;
pub mod exporthtml;
pub mod exportlatex;
pub mod exporttypst;
pub mod glosses;
pub mod import;
pub mod lines;
pub mod texts;
#[cfg(feature = "pdf")]
pub mod typstpdf;
pub mod update;

#[cfg(feature = "morpheus")]
pub use morpheus_sys::morpheus_check;

pub use exportfodt::ExportFodt;
pub use exporthtml::ExportHTML;
pub use exportlatex::ExportLatex;
pub use exporttypst::ExportTypst;

use glosses::Gloss;
use glosses::Glosses;
use texts::{Text, Word, WordType};

//https://www.reddit.com/r/rust/comments/1ggl7am/how_to_use_typst_as_programmatically_using_rust/

use icu::locale::locale;
use icu_collator::Collator;
use icu_collator::options::CaseLevel;
use icu_collator::options::CollatorOptions;
use icu_collator::options::Strength;
use icu_provider_blob::BlobDataProvider;

use quick_xml::Reader;
use quick_xml::events::Event;
use quick_xml::name::QName;

use std::collections::BTreeMap;
use std::collections::{HashMap, HashSet};
//use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
//use ahash::AHashMap as HashMap;

use std::io::{Cursor, Read, Write};
use zip::ZipArchive;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use std::borrow::Cow;
use std::fmt;
use std::fs;

//a plain file name which is safe to join onto a directory: no path separators and not . or ..
pub fn is_safe_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

//write to a temp file then rename, so a crash never leaves a half written file
fn write_file_atomic(path: &str, contents: &str) -> Result<(), GlosserError> {
    let tmp_path = format!("{}.tmp", path);
    fs::write(&tmp_path, contents)
        .map_err(|e| GlosserError::Other(format!("error writing {}: {}", tmp_path, e)))?;
    fs::rename(&tmp_path, path)
        .map_err(|e| GlosserError::Other(format!("error renaming {} to {}: {}", tmp_path, path, e)))
}
use std::ops::Bound;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::LazyLock;
use uuid::Uuid;

//section.subsection labels for WordType::Section; compiled once, rather than on every page
static SECTION_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new("([0-9]+)[.]([0-9]+)").unwrap());

//Greek collator for sorting glosses and the index; built once per process, rather than on every page.
//requires icu_provider's "sync" feature (Arc instead of Rc), so that Collator is Sync
static GREEK_COLLATOR: LazyLock<Collator> = LazyLock::new(|| {
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Quaternary);
    options.case_level = Some(CaseLevel::Off); //whether to distinguish case above the tertiary level
    let blob_provider = BlobDataProvider::try_new_from_static_blob(include_bytes!(
        "../greek_collation_blob.postcard"
    ))
    .unwrap();

    Collator::try_new_with_buffer_provider(
        &blob_provider,
        locale!("el-u-kn-true").into(), //kn-true means to sort numbers numerically rather than as strings
        options,
    )
    .expect("Greek collation data present")
});

//the Greek collator's sort key for s, as lowercase hex: comparing two of these as plain strings
//gives the same order as GREEK_COLLATOR.compare, e.g. so the browser can sort glosses the same way
pub fn collation_key(s: &str) -> String {
    use std::fmt::Write;
    let mut bytes: Vec<u8> = Vec::new();
    let _ = GREEK_COLLATOR.as_borrowed().write_sort_key_to(s, &mut bytes);
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

type WordUuid = Uuid;
type GlossUuid = Uuid;

//build a vec of these in one pass:
// we need a hash of the glosses with a gloss_id key and pointer to the gloss value in the gloss vec as value
// we need a hash of the arrowed words: word_id as key, gloss_id as value
//
// create a hash with gloss_id as key and total_count and arrowed_seq in a struct as the value
// as we build GlossOccurrance, query the arrowed_words hash which we built ahead of time
// if found add current seq value to the gloss-count-seq hash table.
// we also keep track of the running count of each gloss there which then serves as the total count at the end.
pub struct TextPage {
    pub name: String,
    pub page: String,
}

#[derive(Debug, Clone)]
pub struct GlossOccurrance<'a> {
    word: &'a Word,
    gloss: Option<&'a Gloss>,
    running_count: Option<usize>,
    total_count: Option<usize>,
    arrowed_state: ArrowedState,
}

pub struct GlossSeqCount {
    count: usize,
    arrowed_seq: Option<usize>,
}

pub struct GlossPageOptions {
    pub filter_unique: bool,
    pub filter_invisible: bool,
    pub sort_key: bool,
}

#[derive(Debug, PartialEq)]
pub enum GlosserError {
    NotFound(String),
    InvalidInput(String),
    Other(String),
    ArrowedWordTwice(String),
    ArrowedGlossTwice(String),
    ArrowedWordNotFound(String),
    ArrowedGlossNotFound(String),
    ArrowedWordsGlossDoesNotMatchText(String), // (None or different)
    ArrowedGlossIsInvalid(String),
    DuplicateWordIdInTexts(String),
    ReferencedGlossIdDoesNotExistInGlossOrInvalid(String),
    //
    GlossParentDoesNotExistOrInvalid(String),
    NonWordTypeIsArrowed(String), // (only WordType::Word should be arrowed)
    NonWordTypeIsGlossed(String), // (glosses should only be assigned for WordType::Word)
    SetGlossWordIsArrowed,
    SetGlossWordNotFound,
    ArrowWordWrongGloss,
    ArrowWordNotFound,
    ArrowWordWordAlreadyArrowed,
    ArrowWordGlossAlreadyArrowed,
    GlossMissingField,
    UpdateGlossNotFound,
    AddGlossNoGlossFile,
    WordNotFound,
    WordEmpty,
    WordTypeNotAllowed,
    WordIsArrowed,
    WordHasAppCrit,
    WordIsTextBoundary,
    WordGlossedNonWordType,
    WordLastOnPage,
}

impl fmt::Display for GlosserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GlosserError::NotFound(msg) => write!(f, "Not found: {}", msg),
            GlosserError::InvalidInput(msg) => write!(f, "Invalid input: {}", msg),
            GlosserError::Other(msg) => write!(f, "Other error: {}", msg),

            GlosserError::ArrowedWordTwice(msg) => write!(f, "Not found: {}", msg), /* 1 */
            GlosserError::ArrowedGlossTwice(msg) => write!(f, "Not found: {}", msg), /* 2 */
            GlosserError::ArrowedWordNotFound(msg) => write!(f, "Not found: {}", msg), /* 3 */
            GlosserError::ArrowedGlossNotFound(msg) => write!(f, "Not found: {}", msg), /* 4 */
            GlosserError::ArrowedWordsGlossDoesNotMatchText(msg) => write!(f, "Not found: {}", msg), /* 5 */ //(None or different)
            GlosserError::ArrowedGlossIsInvalid(msg) => write!(f, "Not found: {}", msg), /* 6 */
            GlosserError::DuplicateWordIdInTexts(msg) => write!(f, "Not found: {}", msg), /* 7 */
            GlosserError::ReferencedGlossIdDoesNotExistInGlossOrInvalid(msg) => {
                write!(f, "Not found: {}", msg)
            } /* 8 */
            GlosserError::GlossParentDoesNotExistOrInvalid(msg) => write!(f, "Not found: {}", msg), /* 9 */
            GlosserError::NonWordTypeIsArrowed(msg) => write!(f, "Not found: {}", msg), /* 10 */ //(only WordType::Word should be arrowed)
            GlosserError::NonWordTypeIsGlossed(msg) => write!(f, "Not found: {}", msg), /* 11 */ //(glosses should only be assigned for WordType::Word)
            GlosserError::SetGlossWordIsArrowed => write!(f, "Set Gloss: Word is already arrowed"),
            GlosserError::SetGlossWordNotFound => write!(f, "Set Gloss: Word not found"),
            GlosserError::ArrowWordWrongGloss => write!(f, "Arrow Word: Wrong gloss"),
            GlosserError::ArrowWordNotFound => write!(f, "Arrow Word: Not Found"),
            GlosserError::ArrowWordWordAlreadyArrowed => {
                write!(f, "Arrow Word: Word Already Arrowed")
            }
            GlosserError::ArrowWordGlossAlreadyArrowed => {
                write!(f, "Arrow Word: Gloss Already Arrowed")
            }
            GlosserError::GlossMissingField => {
                write!(f, "Gloss: lemma, pos, and def must not be empty")
            }
            GlosserError::UpdateGlossNotFound => write!(f, "Update Gloss: Gloss not found"),
            GlosserError::AddGlossNoGlossFile => {
                write!(f, "Add Gloss: Sequence has no gloss file")
            }
            GlosserError::WordNotFound => write!(f, "Word not found"),
            GlosserError::WordEmpty => write!(f, "Word text must not be empty for this type"),
            GlosserError::WordTypeNotAllowed => write!(f, "That word type is not allowed"),
            GlosserError::WordIsArrowed => {
                write!(f, "The word is arrowed: remove the arrow first")
            }
            GlosserError::WordHasAppCrit => {
                write!(f, "The word has an apparatus criticus entry")
            }
            GlosserError::WordIsTextBoundary => {
                write!(
                    f,
                    "The word marks the start or end of a text in the sequence"
                )
            }
            GlosserError::WordGlossedNonWordType => {
                write!(
                    f,
                    "The word is glossed: remove the gloss before changing its type"
                )
            }
            GlosserError::WordLastOnPage => {
                write!(f, "Cannot delete the only word on a page")
            }
        }
    }
}

//the word id where a gloss is arrowed
#[derive(Default, Clone, Debug, PartialEq)]
pub struct GlossArrow {
    gloss_uuid: GlossUuid,
    word_uuid: WordUuid,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct SequenceDescription {
    pub name: String,
    pub start_page: usize,
    //when true, the exporters don't add blank pages between texts
    //(xml: <sequence_description no_blank_pages="true">)
    pub no_blank_pages: bool,
    pub gloss_names: Vec<String>,
    pub texts: Vec<TextDescription>,
    pub arrowed_words: Vec<GlossArrow>,
}

impl SequenceDescription {
    pub fn to_xml(&self) -> Result<String, quick_xml::Error> {
        write_seq_desc_xml(self)
    }

    pub fn from_xml(s: &str) -> Result<SequenceDescription, quick_xml::Error> {
        read_seq_desc_xml(s)
    }
}

//for the index of arrowed words at the back of the book
pub struct ArrowedWordsIndex {
    gloss_lemma: String,
    gloss_sort: String,
    page_number: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ArrowedState {
    Visible,
    Arrowed,
    Invisible,
}

#[derive(Default, Clone, Debug, PartialEq)]
pub struct TextDescription {
    pub display: bool,
    pub text: String, //the file_name of the text xml
    pub words_per_page: String,
    pub start: Option<WordUuid>,
    pub end: Option<WordUuid>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Sequence {
    pub sequence_description: SequenceDescription,
    pub glosses: Vec<Glosses>,
    pub texts: Vec<Text>,
}

impl Sequence {
    pub fn from_xml(file_path: &str) -> Result<Sequence, GlosserError> {
        if let Ok(contents) = fs::read_to_string(file_path)
            && let Ok(sequence) = SequenceDescription::from_xml(&contents)
        {
            let mut seq = Sequence {
                sequence_description: sequence,
                texts: vec![],
                glosses: vec![],
            };

            let seq_dir = if let Some(last_slash_index) = file_path.rfind('/') {
                file_path[..last_slash_index].to_string()
            } else {
                String::from("")
            };

            let names = seq
                .sequence_description
                .gloss_names
                .iter()
                .chain(seq.sequence_description.texts.iter().map(|t| &t.text));
            for name in names {
                if !is_safe_file_name(name) {
                    return Err(GlosserError::InvalidInput(format!(
                        "invalid file name: {}",
                        name
                    )));
                }
            }

            for g in &seq.sequence_description.gloss_names {
                let gloss_path = format!("{}/{}", seq_dir, g);
                if let Ok(contents) = fs::read_to_string(&gloss_path)
                    && let Ok(gloss) = Glosses::from_xml(&contents)
                {
                    seq.glosses.push(gloss);
                } else {
                    println!("Error reading gloss");
                    return Err(GlosserError::NotFound(format!(
                        "Gloss not found: {}",
                        gloss_path
                    )));
                }
            }

            for t in &seq.sequence_description.texts {
                let text_path = format!("{}/{}", seq_dir, t.text);
                if let Ok(contents) = fs::read_to_string(&text_path)
                    && let Ok(text) = Text::from_xml(&contents, None, None)
                {
                    seq.texts.push(text);
                } else {
                    println!("Error reading text");
                    return Err(GlosserError::NotFound(format!(
                        "Text not found: {}",
                        text_path
                    )));
                }
            }

            if seq.texts.is_empty() || seq.glosses.is_empty() {
                return Err(GlosserError::NotFound(String::from(
                    "text or gloss not found",
                )));
            }
            Ok(seq)
        } else {
            Err(GlosserError::NotFound(String::from("sequence not found")))
        }
    }

    pub fn to_xml(&self, output_path: &str, seq_name: &str) -> Result<(), GlosserError> {
        let desc = &self.sequence_description;
        if desc.gloss_names.len() != self.glosses.len() || desc.texts.len() != self.texts.len() {
            return Err(GlosserError::InvalidInput(String::from(
                "sequence description does not match its glosses or texts",
            )));
        }
        let names = std::iter::once(seq_name)
            .chain(desc.gloss_names.iter().map(String::as_str))
            .chain(desc.texts.iter().map(|t| t.text.as_str()));
        for name in names {
            if !is_safe_file_name(name) {
                return Err(GlosserError::InvalidInput(format!(
                    "invalid file name: {}",
                    name
                )));
            }
        }

        //serialize everything before writing, so an xml error doesn't leave some files written
        let xml_err = |e: quick_xml::Error| GlosserError::Other(format!("xml error: {}", e));
        let mut files = vec![];
        for (g, name) in self.glosses.iter().zip(&desc.gloss_names) {
            files.push((name.as_str(), g.to_xml().map_err(xml_err)?));
        }
        for (t, t_desc) in self.texts.iter().zip(&desc.texts) {
            files.push((t_desc.text.as_str(), t.to_xml().map_err(xml_err)?));
        }
        //sequence file last, so it's only updated once its glosses and texts are written
        files.push((seq_name, desc.to_xml().map_err(xml_err)?));

        for (name, xml) in files {
            write_file_atomic(&format!("{}/{}", output_path, name), &xml)?;
        }
        Ok(())
    }

    pub fn make_glosses_hash(&self) -> HashMap<GlossUuid, &Gloss> {
        let mut glosses_hash = HashMap::default();
        for gloss_file in &self.glosses {
            for gloss in &gloss_file.gloss {
                glosses_hash.insert(gloss.uuid, gloss);
            }
        }
        glosses_hash
    }

    pub fn make_arrowed_words_hash(&self) -> HashMap<WordUuid, GlossUuid> {
        let mut arrowed_words_hash: HashMap<WordUuid, GlossUuid> = HashMap::default();
        for arrowed_word in &self.sequence_description.arrowed_words {
            arrowed_words_hash.insert(arrowed_word.word_uuid, arrowed_word.gloss_uuid);
        }
        arrowed_words_hash
    }

    pub fn process(&self) -> Result<Vec<Vec<GlossOccurrance<'_>>>, GlosserError> {
        if !self.texts.is_empty() && !self.glosses.is_empty() {
            let glosses_hash = self.make_glosses_hash();
            let arrowed_words_hash = self.make_arrowed_words_hash();

            if self.verify(&arrowed_words_hash, &glosses_hash).is_err() {
                return Err(GlosserError::InvalidInput(String::from(
                    "Invalid input: Has errors",
                )));
            }

            let mut gloss_seq_count: HashMap<GlossUuid, GlossSeqCount> = HashMap::default();

            let mut res: Vec<Vec<GlossOccurrance>> = vec![];
            let mut i = 0;
            for t in &self.texts {
                let mut text_vec = vec![];
                for w in &t.words {
                    let mut gloss: Option<&Gloss> = None;
                    let gloss_seq = if let Some(g) = w.gloss_uuid {
                        if let Some(temp_gloss_ref) = glosses_hash.get(&g) {
                            gloss = Some(temp_gloss_ref);
                        }
                        if let Some(arrowed_gloss_uuid) = arrowed_words_hash.get(&w.uuid)
                            && gloss.is_some()
                            && *arrowed_gloss_uuid == gloss.unwrap().uuid
                        {
                            Some(i)
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    let mut running_count: Option<usize> = None;
                    let mut real_gloss_seq: Option<usize> = None;
                    if let Some(g) = gloss {
                        if let Some(gsc) = gloss_seq_count.get_mut(&g.uuid) {
                            // if g.lemma == "περί" {
                            //     println!("{} {} {}", g.lemma, gsc.count, t.text_name);
                            // }
                            gsc.count += 1;
                            running_count = Some(gsc.count);
                            real_gloss_seq = gsc.arrowed_seq;
                            gsc.arrowed_seq = if gsc.arrowed_seq.is_some() {
                                gsc.arrowed_seq
                            } else {
                                gloss_seq
                            };
                        } else {
                            running_count = Some(1);
                            real_gloss_seq = gloss_seq;
                            gloss_seq_count.insert(
                                g.uuid,
                                GlossSeqCount {
                                    count: 1,
                                    arrowed_seq: gloss_seq,
                                },
                            );
                        }
                    }

                    text_vec.push(GlossOccurrance {
                        word: w,
                        gloss, //gloss or None
                        arrowed_state: if real_gloss_seq.is_some() && real_gloss_seq.unwrap() < i {
                            ArrowedState::Invisible
                        } else if gloss_seq.is_some() && gloss_seq.unwrap() == i {
                            ArrowedState::Arrowed
                        } else {
                            ArrowedState::Visible
                        },
                        running_count,
                        total_count: None, //for now, we won't know total count until the end of this loop, so set it then
                    });
                    i += 1;
                }

                res.push(text_vec);
            }

            //now we can set gloss total counts, since we've gone through the whole sequence of words
            for text in &mut res {
                for gloss_occurrance in text {
                    if let Some(go_g) = gloss_occurrance.gloss
                        && let Some(gsc) = gloss_seq_count.get(&go_g.uuid)
                    {
                        gloss_occurrance.total_count = Some(gsc.count);
                    }
                }
            }

            Ok(res)
        } else {
            Err(GlosserError::NotFound(String::from(
                "Gloss or texts not found",
            )))
        }
    }

    //1 ArrowedWordTwice
    //2 ArrowedGlossTwice
    //3 ArrowedWordNotFound
    //4 ArrowedGlossNotFound
    //5 ArrowedWordsGlossDoesNotMatchText (None or different)
    //6 ArrowedGlossIsInvalid
    //7 DuplicateWordIdInTexts
    //8 ReferencedGlossIdDoesNotExistInGlossOrInvalid
    //
    //9 GlossParentDoesNotExistOrInvalid
    //10 NonWordTypeIsArrowed (only WordType::Word should be arrowed)
    //11 NonWordTypeIsGlossed (glosses should only be assigned for WordType::Word)
    //
    // arrowed words:
    // 1. check that word_ids are not arrowed twice
    // 2. check that gloss_ids are not arrowed twice
    // 3. check that arrowed word_ids actually appear in the text words
    // 4. check that arrowed gloss_ids actually appear in the gloss
    // 5ab. check that gloss_id for arrowed word is not None (a) AND is the same (b) gloss_id assigned to that word in the text
    // 6. check that the gloss has a status which does not equal 0
    //
    // gloss
    // check that each gloss_id only appears once
    // To do9: be sure gloss's parent_id, if set, exists in gloss and its status is not 0
    //
    // text
    // 7. check that each word_id only appears once
    // 8. check that the gloss_id associated with each word exists in the gloss and that its status is not 0
    //
    // To do10: add check that only WordType::Words are glossed and that all arrowed words are of type WordType::Word
    pub fn verify(
        &self,
        arrowed_words_hash: &HashMap<WordUuid, GlossUuid>,
        glosses_hash: &HashMap<GlossUuid, &Gloss>,
    ) -> Result<(), GlosserError> {
        //let mut has_errors = false;

        let mut seen_arrowed_words = HashSet::<WordUuid>::default();
        let mut seen_arrowed_glosses = HashSet::<GlossUuid>::default();
        // check that arrowed word_ids and gloss_ids are unique:
        // a word should not be arrowed twice
        // and a gloss should not be arrowed twice
        for s in &self.sequence_description.arrowed_words {
            if !seen_arrowed_words.insert(s.word_uuid) {
                println!("duplicate word_id in arrowed words {}", s.word_uuid);
                // 1
                //has_errors = true;
                return Err(GlosserError::ArrowedWordTwice(format!(
                    "duplicate word_id in arrowed words {}",
                    s.word_uuid
                )));
            }
            if !seen_arrowed_glosses.insert(s.gloss_uuid) {
                println!("duplicate gloss_uuid in arrowed words {}", s.gloss_uuid);
                // 2
                //has_errors = true;
                return Err(GlosserError::ArrowedGlossTwice(format!(
                    "duplicate gloss_uuid in arrowed words {}",
                    s.gloss_uuid
                )));
            }
        }

        let mut seen_words = HashSet::<WordUuid>::default();
        let count_arrowed_words = arrowed_words_hash.len();
        let mut found_arrowed_words = 0;

        for t in &self.texts {
            for w in &t.words {
                if !seen_words.insert(w.uuid) {
                    println!(
                        "duplicate word uuid found in text {}, word {}",
                        t.text_name, w.uuid
                    );
                    // 7
                    //has_errors = true;
                    return Err(GlosserError::DuplicateWordIdInTexts(format!(
                        "duplicate word uuid found in text {}, word {}",
                        t.text_name, w.uuid
                    )));
                }
                if let Some(g) = w.gloss_uuid {
                    if w.word_type != WordType::Word {
                        println!(
                            "non-word type is glossed: text: {}, word: {}",
                            t.text_name, w.uuid
                        );
                        return Err(GlosserError::NonWordTypeIsGlossed(format!(
                            "non-word type is glossed: text: {}, word: {}",
                            t.text_name, w.uuid
                        )));
                    }
                    if let Some(gloss) = glosses_hash.get(&g) {
                        if gloss.status == 0 {
                            println!("gloss {} set for word {} has status == 0", g, w.uuid);
                            // 8
                            //has_errors = true;
                            return Err(
                                GlosserError::ReferencedGlossIdDoesNotExistInGlossOrInvalid(
                                    format!("gloss {} set for word {} has status == 0", g, w.uuid),
                                ),
                            );
                        }
                    } else {
                        println!(
                            "gloss {} set for word {} does not exist in gloss",
                            g, w.uuid
                        );
                        // 8
                        //has_errors = true;
                        return Err(GlosserError::ReferencedGlossIdDoesNotExistInGlossOrInvalid(
                            format!(
                                "gloss {} set for word {} does not exist in gloss",
                                g, w.uuid
                            ),
                        ));
                    }
                }
                // go through every word in sequence, if it is arrowed
                // compare the gloss_id in arrowed list to the gloss_id assigned to the arrowed word
                if let Some(arrowed_gloss) = arrowed_words_hash.get(&w.uuid) {
                    found_arrowed_words += 1;
                    if w.word_type != WordType::Word {
                        println!("non-word type is arrowed: {}", w.uuid);
                        return Err(GlosserError::NonWordTypeIsArrowed(format!(
                            "non-word type is arrowed: {}",
                            w.uuid
                        )));
                    } else if w.gloss_uuid.is_none() {
                        // 5a : arrowed gloss is not set on word in text
                        //has_errors = true;
                        println!("arrowed word has a gloss which is not set: {}", w.uuid);
                        return Err(GlosserError::ArrowedWordsGlossDoesNotMatchText(format!(
                            "arrowed word has a gloss which is not set: {}",
                            w.uuid
                        )));
                    } else if *arrowed_gloss != w.gloss_uuid.unwrap() {
                        let a = glosses_hash.get(&w.gloss_uuid.unwrap());
                        let b = glosses_hash.get(arrowed_gloss);

                        println!(
                            "arrow gloss doesn't match text's gloss {} g1: {} s1: {} g2: {} s2: {}",
                            w.word,
                            a.unwrap().status,
                            a.unwrap().lemma,
                            b.unwrap().status,
                            b.unwrap().lemma,
                        );
                        // 5b
                        //has_errors = true;
                        return Err(GlosserError::ArrowedWordsGlossDoesNotMatchText(format!(
                            "arrow gloss doesn't match text's gloss {} g1: {} s1: {} g2: {} s2: {}",
                            w.word,
                            a.unwrap().status,
                            a.unwrap().lemma,
                            b.unwrap().status,
                            b.unwrap().lemma,
                        )));
                    } else if glosses_hash.get(arrowed_gloss).is_none() {
                        // 4 : arrowed gloss exists in gloss
                        //has_errors = true;
                        println!(
                            "arrowed gloss id does not exist in gloss: {}",
                            arrowed_gloss
                        );

                        return Err(GlosserError::ArrowedGlossNotFound(format!(
                            "arrowed gloss id does not exist in gloss: {}",
                            arrowed_gloss
                        )));
                    } else if let Some(g) = glosses_hash.get(arrowed_gloss)
                        && g.status == 0
                    {
                        // 6 :  status != 0
                        //has_errors = true;
                        println!("gloss with status 0 is arrowed: {}", arrowed_gloss);
                        return Err(GlosserError::ArrowedGlossIsInvalid(format!(
                            "gloss with status 0 is arrowed: {}",
                            arrowed_gloss
                        )));
                    }
                }
            }
        }

        if count_arrowed_words != found_arrowed_words {
            // 3 number of arrowed words does not match number found in words
            //has_errors = true;
            println!(
                "didn't find correct number of arrowed words; arrowed: {}, found in texts: {}",
                count_arrowed_words, found_arrowed_words
            );
            return Err(GlosserError::ArrowedWordNotFound(format!(
                "didn't find correct number of arrowed words; arrowed: {}, found in texts: {}",
                count_arrowed_words, found_arrowed_words
            )));
        }
        //has_errors
        Ok(())
    }

    pub fn get_glosses(&self, key: &str, num: usize) -> (Vec<Gloss>, Option<Uuid>) {
        // key on the uuid too, so glosses with the same sort key (e.g. two πλήν) don't overwrite each other
        let mut map: BTreeMap<(String, Uuid), &Gloss> = BTreeMap::default();

        for g in &self.glosses {
            for gg in &g.gloss {
                if gg.status > 0 {
                    map.insert((gg.sort_key.to_lowercase(), gg.uuid), gg);
                }
            }
        }

        // the nil uuid sorts before every entry whose sort key equals the search key
        let search = (key.to_string(), Uuid::nil());

        let mut res_before: Vec<Gloss> = map
            .range::<(String, Uuid), (Bound<&(String, Uuid)>, Bound<&(String, Uuid)>)>((
                Unbounded,
                Excluded(&search),
            ))
            // Reverse the iterator to start from the items closest to the search key
            .rev()
            .take(if num > 0 { num - 1 } else { 0 })
            .map(|(_key, value)| (*value).clone())
            .collect();

        let mut res_equal_and_after: Vec<Gloss> = map
            .range::<(String, Uuid), (Bound<&(String, Uuid)>, Bound<&(String, Uuid)>)>((
                Included(&search),
                Unbounded,
            ))
            .take(num)
            .map(|(_key, value)| (*value).clone())
            .collect();

        let selected = if res_equal_and_after.is_empty() {
            None
        } else {
            Some(res_equal_and_after.first().unwrap().uuid)
        };

        res_before.reverse();
        res_before.append(&mut res_equal_and_after);
        (res_before, selected)
    }

    pub fn make_document(
        &self,
        gloss_occurrances: &[Vec<GlossOccurrance>],
        export: &impl ExportDocument,
        options: &GlossPageOptions,
    ) -> String {
        let mut arrowed_words_index: Vec<ArrowedWordsIndex> = vec![];
        let mut page_number = self.sequence_description.start_page;

        let mut appcrit_hash = HashMap::default();
        for t in &self.texts {
            if let Some(appcrits) = &t.appcrits {
                for ap in appcrits {
                    appcrit_hash.insert(ap.word_uuid, ap.entry.clone());
                }
            }
        }

        let mut doc = export.document_start(&self.sequence_description.name, page_number);
        //if page_number is even, insert blank page
        if page_number.is_multiple_of(2) {
            doc.push_str(export.blank_page().as_str());
            page_number += 1;
        }
        let mut text_index = 0;
        for (t_idx, t) in self.texts.iter().enumerate() {
            //set pages vector from comma separated string
            let mut pages: Vec<usize> = vec![];
            if !self.sequence_description.texts[t_idx]
                .words_per_page
                .is_empty()
            {
                pages = self.sequence_description.texts[t_idx]
                    .words_per_page
                    .split(',')
                    .filter_map(|s| s.trim().parse::<usize>().ok())
                    .collect();
            }

            let mut index = 0;
            // should this text be displayed or not?: former used a variabld on the text itself
            if !self.sequence_description.texts[t_idx].display {
                text_index += 1;
                continue;
            }

            for (i, w) in pages.iter().enumerate() {
                if i == pages.len() - 1 {
                    doc.push_str(
                        make_page(
                            &gloss_occurrances[text_index][index..],
                            &appcrit_hash,
                            export,
                            if i == 0 { "" } else { &t.text_name },
                            &mut arrowed_words_index,
                            page_number,
                            options,
                            false,
                        )
                        .as_str(),
                    );
                    let count = gloss_occurrances[text_index].len() - index;
                    index += count;
                } else {
                    if gloss_occurrances[text_index].len() < index + w {
                        println!(
                            "go out of range text: {}, len: {}, range: {}",
                            text_index,
                            gloss_occurrances[text_index].len(),
                            index + w
                        );
                        //return String::from("");
                        continue;
                    }
                    // else {
                    //     println!("go in range text: {}", text_index);
                    // }
                    doc.push_str(
                        make_page(
                            &gloss_occurrances[text_index][index..index + w],
                            &appcrit_hash,
                            export,
                            if i == 0 { "" } else { &t.text_name },
                            &mut arrowed_words_index,
                            page_number,
                            options,
                            paragraph_continues(&gloss_occurrances[text_index][index + w..]),
                        )
                        .as_str(),
                    );
                    index += w;
                }
                page_number += 1;
            }
            //blank pages so the next text starts on a right-hand page, after at least one blank page
            if !self.sequence_description.no_blank_pages {
                if !page_number.is_multiple_of(2) {
                    page_number += 1;
                    doc.push_str(export.blank_page().as_str());
                }
                doc.push_str(export.blank_page().as_str());
                page_number += 1;
            }
            text_index += 1;
        }
        //make index
        if !arrowed_words_index.is_empty() {
            let collator = GREEK_COLLATOR.as_borrowed();
            arrowed_words_index.sort_by(|a, b| {
                collator.compare(&a.gloss_sort, &b.gloss_sort)
                // a.gloss_sort
                //     .to_lowercase()
                //     .cmp(&b.gloss_sort.to_lowercase())
            });

            doc.push_str(export.make_index(&arrowed_words_index).as_str());
        }

        doc.push_str(&export.document_end());
        doc
    }

    pub fn make_single_page(
        &self,
        gloss_occurrances: &[Vec<GlossOccurrance>],
        export: &impl ExportDocument,
        options: &GlossPageOptions,
        selected_page_number: usize,
    ) -> Option<TextPage> {
        let mut arrowed_words_index: Vec<ArrowedWordsIndex> = vec![];
        let mut page_number = self.sequence_description.start_page;

        let appcrit_hash = HashMap::default();
        // for t in &seq.texts {
        //     if let Some(appcrits) = &t.appcrits {
        //         for ap in &appcrits.appcrits {
        //             appcrit_hash.insert(ap.word_uuid, ap.entry.clone());
        //         }
        //     }
        // }

        //let doc = String::from(""); //export.document_start(&seq.sequence_description.name, page_number);
        //if page_number is even, insert blank page

        let mut text_index = 0;
        for (t_idx, t) in self.texts.iter().enumerate() {
            //set pages vector from comma separated string
            let mut pages: Vec<usize> = vec![];
            if !self.sequence_description.texts[t_idx]
                .words_per_page
                .is_empty()
            {
                pages = self.sequence_description.texts[t_idx]
                    .words_per_page
                    .split(',')
                    .filter_map(|s| s.trim().parse::<usize>().ok())
                    .collect();
            }

            let mut index = 0;
            // should this text be displayed or not?: former used a variabld on the text itself
            if !self.sequence_description.texts[t_idx].display {
                text_index += 1;
                continue;
            }

            for (i, w) in pages.iter().enumerate() {
                if i == pages.len() - 1 {
                    if page_number == selected_page_number {
                        return Some(TextPage {
                            name: self.texts[text_index].text_name.clone(),
                            page: make_page(
                                &gloss_occurrances[text_index][index..],
                                &appcrit_hash,
                                export,
                                if i == 0 { "" } else { &t.text_name },
                                &mut arrowed_words_index,
                                page_number,
                                options,
                                false,
                            ),
                        });
                    }
                    let count = gloss_occurrances[text_index].len() - index;
                    index += count;
                } else {
                    if gloss_occurrances[text_index].len() < index + w {
                        println!(
                            "go out of range text: {}, len: {}, range: {}",
                            text_index,
                            gloss_occurrances[text_index].len(),
                            index + w
                        );
                        //return String::from("");
                        continue;
                    }
                    // else {
                    //     println!("go in range text: {}", text_index);
                    // }
                    if page_number == selected_page_number {
                        return Some(TextPage {
                            name: self.texts[text_index].text_name.clone(),
                            page: make_page(
                                &gloss_occurrances[text_index][index..index + w],
                                &appcrit_hash,
                                export,
                                if i == 0 { "" } else { &t.text_name },
                                &mut arrowed_words_index,
                                page_number,
                                options,
                                paragraph_continues(&gloss_occurrances[text_index][index + w..]),
                            ),
                        });
                    }
                    index += w;
                }
                page_number += 1;
            }
            text_index += 1;
        }

        //doc.push_str(&export.document_end());
        None //error
    }

    //page number containing word_uuid, using the same pagination as make_single_page
    pub fn get_page_for_word(&self, word_uuid: WordUuid) -> Option<usize> {
        let mut page_number = self.sequence_description.start_page;
        for (t_idx, t) in self.texts.iter().enumerate() {
            let text_description = &self.sequence_description.texts[t_idx];
            if !text_description.display {
                continue;
            }
            let pages: Vec<usize> = text_description
                .words_per_page
                .split(',')
                .filter_map(|s| s.trim().parse::<usize>().ok())
                .collect();

            let word_index = t.words.iter().position(|w| w.uuid == word_uuid);
            let mut index = 0;
            for (i, w) in pages.iter().enumerate() {
                if i == pages.len() - 1 {
                    //last page holds the rest of the text
                    if word_index.is_some_and(|wi| wi >= index) {
                        return Some(page_number);
                    }
                    index = t.words.len();
                } else {
                    if t.words.len() < index + w {
                        //make_single_page skips out of range pages without counting them
                        continue;
                    }
                    if word_index.is_some_and(|wi| wi >= index && wi < index + w) {
                        return Some(page_number);
                    }
                    index += w;
                }
                page_number += 1;
            }
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GlossWordOccurrence {
    pub word: Word,
    pub text_name: String,
    pub section: Option<String>, //most recent section before the word in its text
    pub line: Option<String>, //most recent verse line, only if it is closer to the word than the section
    pub arrowed: bool,
}

//all words in the sequence glossed with gloss_uuid, in order of appearance across the sequence's texts
pub fn get_words_for_gloss(seq: &Sequence, gloss_uuid: GlossUuid) -> Vec<GlossWordOccurrence> {
    let arrowed_words_hash = seq.make_arrowed_words_hash();
    let mut res = vec![];
    for t in &seq.texts {
        let mut section: Option<String> = None;
        let mut line: Option<String> = None;
        for w in &t.words {
            if w.word_type == WordType::Section {
                section = Some(w.word.replace("[section]", ""));
                line = None;
            } else if w.word_type == WordType::VerseLine {
                line = Some(w.word.replace("[line]", ""));
            } else if w.gloss_uuid == Some(gloss_uuid) {
                res.push(GlossWordOccurrence {
                    word: w.clone(),
                    text_name: t.text_name.clone(),
                    section: section.clone(),
                    line: line.clone(),
                    arrowed: arrowed_words_hash.get(&w.uuid) == Some(&gloss_uuid),
                });
            }
        }
    }
    res
}

pub trait ExportDocument {
    fn document_start(&self, title: &str, start_page: usize) -> String;
    fn blank_page(&self) -> String;
    fn page_start(&self, title: &str, page_number: usize) -> String;
    //continues: the page's last paragraph continues on the next page
    fn make_text(
        &self,
        gloss_occurrances: &[GlossOccurrance],
        appcrit_hash: &HashMap<WordUuid, String>,
        continues: bool,
    ) -> String;
    fn page_gloss_start(&self) -> String;
    fn gloss_entry(&self, gloss_occurrance: &GlossOccurrance, lemma: Option<&str>) -> String;
    fn page_end(&self) -> String;
    fn make_index(&self, arrowed_words_index: &[ArrowedWordsIndex]) -> String;
    fn document_end(&self) -> String;
}

//used for index
fn get_small_lemma(s: &str) -> String {
    let a = s.split(",");
    let mut res = String::from("");
    for parts in a {
        if parts.trim() != "—" {
            res = parts.trim().to_string();
            break;
        }
    }
    if res.is_empty() {
        res = s.trim().to_string();
    }
    res
}

fn filter_and_sort_glosses<'a>(
    gloss_occurrances: &'a [GlossOccurrance],
    arrowed_words_index: &mut Vec<ArrowedWordsIndex>,
    page_number: usize,
    options: &GlossPageOptions,
) -> Vec<GlossOccurrance<'a>> {
    let mut unique: HashMap<GlossUuid, GlossOccurrance> = HashMap::default();
    let mut sorted_glosses: Vec<GlossOccurrance> = vec![];
    for g in gloss_occurrances {
        if g.word.word_type == WordType::Word {
            if options.filter_invisible && g.arrowed_state == ArrowedState::Invisible {
                continue;
            }
            if let Some(gg) = &g.gloss {
                if g.arrowed_state == ArrowedState::Arrowed {
                    arrowed_words_index.push(ArrowedWordsIndex {
                        gloss_lemma: get_small_lemma(&gg.lemma),
                        gloss_sort: gg.sort_key.to_owned(),
                        page_number,
                    });
                }
                if options.filter_unique {
                    if g.arrowed_state == ArrowedState::Arrowed || !unique.contains_key(&gg.uuid) {
                        unique.insert(gg.uuid, g.clone());
                    }
                } else {
                    sorted_glosses.push(g.clone());
                }
            } else if !options.filter_invisible {
                sorted_glosses.push(g.clone());
            }
        }
    }

    if options.filter_unique {
        sorted_glosses = unique.values().cloned().collect();
    }
    if options.sort_key {
        let collator = GREEK_COLLATOR.as_borrowed();
        sorted_glosses.sort_by(|a, b| {
            collator.compare(&a.gloss.unwrap().sort_key, &b.gloss.unwrap().sort_key)
        });
    }

    sorted_glosses
}

//does the paragraph at the end of a page continue on the next page? rest: the words after the page
//section numbers are set in the margin, so look past them (e.g. a section followed by a new speaker)
fn paragraph_continues(rest: &[GlossOccurrance]) -> bool {
    rest.iter()
        .map(|g| g.word.word_type)
        .find(|t| !matches!(t, WordType::InvalidType | WordType::Section))
        .is_some_and(|t| t.is_word_or_punctuation())
}

#[allow(clippy::too_many_arguments)]
fn make_page(
    gloss_occurrances: &[GlossOccurrance],
    appcrit_hash: &HashMap<WordUuid, String>,
    export: &impl ExportDocument,
    title: &str,
    arrowed_words_index: &mut Vec<ArrowedWordsIndex>,
    page_number: usize,
    options: &GlossPageOptions,
    continues: bool,
) -> String {
    let mut page = export.page_start(title, page_number);
    page.push_str(&export.make_text(gloss_occurrances, appcrit_hash, continues));

    page.push_str(&export.page_gloss_start());

    let v = filter_and_sort_glosses(gloss_occurrances, arrowed_words_index, page_number, options);

    page.push_str(&get_gloss_string(&v, export));

    page.push_str(&export.page_end());
    page
}

fn get_entity(e: Cow<'_, str>) -> &str {
    match e {
        std::borrow::Cow::Borrowed("lt") => "<",
        std::borrow::Cow::Borrowed("gt") => ">",
        std::borrow::Cow::Borrowed("amp") => "&",
        std::borrow::Cow::Borrowed("apos") => "'",
        std::borrow::Cow::Borrowed("quot") => "\"",
        _ => "",
    }
}

fn push_escaped_html_char(res: &mut String, c: char) {
    match c {
        '&' => res.push_str("&amp;"),
        '<' => res.push_str("&lt;"),
        '>' => res.push_str("&gt;"),
        '"' => res.push_str("&quot;"),
        '\'' => res.push_str("&#39;"),
        _ => res.push(c),
    }
}

//escape text for html element content or a quoted attribute
pub fn escape_html(s: &str) -> String {
    let mut res = String::with_capacity(s.len());
    for c in s.chars() {
        push_escaped_html_char(&mut res, c);
    }
    res
}

//the only markup gloss fields may contain: exact tags, no attributes
const BASIC_HTML_TAGS: [(&str, &str, bool); 4] = [
    ("<i>", "i", true),
    ("</i>", "i", false),
    ("<b>", "b", true),
    ("</b>", "b", false),
];

//escape text for html, but keep <i>, </i>, <b>, and </b> (used for italics in glosses).
//if those tags aren't properly opened, closed, and nested, everything is escaped instead,
//so a stray tag can't restyle the rest of the page.
pub fn escape_html_allow_basic(s: &str) -> String {
    let mut res = String::with_capacity(s.len());
    let mut open: Vec<&str> = vec![];
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        if let Some((tag, name, opening)) = BASIC_HTML_TAGS
            .iter()
            .find(|(tag, _, _)| rest.starts_with(tag))
        {
            if *opening {
                open.push(name);
            } else if open.pop() != Some(name) {
                return escape_html(s);
            }
            res.push_str(tag);
            rest = &rest[tag.len()..];
        } else {
            push_escaped_html_char(&mut res, c);
            rest = &rest[c.len_utf8()..];
        }
    }
    if open.is_empty() { res } else { escape_html(s) }
}

//one pass over the chars, rather than a chain of replace() calls each allocating a new string
fn sanitize_greek(s: &str) -> String {
    let mut res = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{1F71}' => res.push('\u{03AC}'), //acute -> tonos, etc...
            '\u{1FBB}' => res.push('\u{0386}'),
            '\u{1F73}' => res.push('\u{03AD}'),
            '\u{1FC9}' => res.push('\u{0388}'),
            '\u{1F75}' => res.push('\u{03AE}'),
            '\u{1FCB}' => res.push('\u{0389}'),
            '\u{1F77}' => res.push('\u{03AF}'),
            '\u{1FDB}' => res.push('\u{038A}'),
            '\u{1F79}' => res.push('\u{03CC}'),
            '\u{1FF9}' => res.push('\u{038C}'),
            '\u{1F7B}' => res.push('\u{03CD}'),
            '\u{1FEB}' => res.push('\u{038E}'),
            '\u{1F7D}' => res.push('\u{03CE}'),
            '\u{1FFB}' => res.push('\u{038F}'),
            '\u{1FD3}' => res.push('\u{0390}'), //iota + diaeresis + acute
            '\u{1FE3}' => res.push('\u{03B0}'), //upsilon + diaeresis + acute
            '\u{037E}' => res.push('\u{003B}'), //semicolon
            '\u{0387}' => res.push('\u{00B7}'), //middle dot
            '\u{0344}' => res.push_str("\u{0308}\u{0301}"),
            _ => res.push(c),
        }
    }
    res
}

fn get_gloss_string(glosses: &[GlossOccurrance], export: &impl ExportDocument) -> String {
    let mut res = String::from("");
    for g in glosses {
        if let Some(some_gloss) = g.gloss {
            res.push_str(
                export
                    .gloss_entry(g, Some(&sanitize_greek(&some_gloss.lemma)))
                    .as_str(),
            );
        } else {
            res.push_str(export.gloss_entry(g, None).as_str());
        }
    }
    res
}

pub fn read_seq_desc_xml(xml: &str) -> Result<SequenceDescription, quick_xml::Error> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut(); //.trim_text(true); // Trim whitespace from text nodes
    //reader.config_mut().trim_text(true); //we don't want this since it trims spaces around entities e.g. &lt;
    reader.config_mut().enable_all_checks(true);
    reader.config_mut().expand_empty_elements = true;

    let mut buf = Vec::new();

    //let mut glosses = vec![];
    let mut texts = vec![];
    let mut arrowed_words = vec![];
    let mut no_blank_pages = false;

    let mut current_seq_desc: SequenceDescription = Default::default();
    let mut current_text: TextDescription = Default::default();

    let mut tags = vec![];
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if b"SequenceDefinition" == e.name().as_ref() {
                    current_seq_desc = Default::default();
                } else if b"sequence_description" == e.name().as_ref() {
                    for attr in e.attributes().flatten() {
                        if attr.key == QName(b"no_blank_pages") {
                            no_blank_pages = attr.value.as_ref() == b"true";
                        }
                    }
                } else if b"text" == e.name().as_ref() {
                    for attribute_result in e.attributes() {
                        match attribute_result {
                            Ok(attr) => {
                                if attr.key == QName(b"display") {
                                    let display = std::str::from_utf8(&attr.value).unwrap();
                                    current_text.display = display != "false";
                                } else if attr.key == QName(b"file_name") {
                                    let file_name = std::str::from_utf8(&attr.value).unwrap();
                                    current_text.text = file_name.to_string();
                                } else if attr.key == QName(b"start") {
                                    current_text.start = Some(
                                        Uuid::parse_str(std::str::from_utf8(&attr.value).unwrap())
                                            .unwrap(),
                                    );
                                } else if attr.key == QName(b"end") {
                                    current_text.end = Some(
                                        Uuid::parse_str(std::str::from_utf8(&attr.value).unwrap())
                                            .unwrap(),
                                    );
                                }
                            }
                            Err(e) => eprintln!("Error reading attribute: {:?}", e),
                        }
                    }
                } else if b"arrow" == e.name().as_ref() {
                    let mut gloss_uuid: Option<Uuid> = None;
                    let mut word_uuid: Option<Uuid> = None;
                    for attribute_result in e.attributes() {
                        match attribute_result {
                            Ok(attr) => {
                                if attr.key == QName(b"gloss_uuid") {
                                    gloss_uuid = Some(
                                        Uuid::parse_str(std::str::from_utf8(&attr.value).unwrap())
                                            .unwrap(),
                                    );
                                } else if attr.key == QName(b"word_uuid") {
                                    word_uuid = Some(
                                        Uuid::parse_str(std::str::from_utf8(&attr.value).unwrap())
                                            .unwrap(),
                                    );
                                }
                            }
                            Err(e) => eprintln!("Error reading attribute: {:?}", e),
                        }
                    }
                    if let Some(g) = gloss_uuid
                        && let Some(w) = word_uuid
                    {
                        arrowed_words.push(GlossArrow {
                            gloss_uuid: g,
                            word_uuid: w,
                        });
                    } else {
                        panic!();
                    }
                }

                let name: String = std::str::from_utf8(e.name().local_name().as_ref())
                    .expect("Invalid UTF-8")
                    .to_string();
                tags.push(name);
            }
            Ok(Event::GeneralRef(e)) => {
                let text = get_entity(e.decode().unwrap());
                if let Some(this_tag) = tags.last()
                    && !text.is_empty()
                {
                    match this_tag.as_ref() {
                        "name" => current_seq_desc.name.push_str(text),
                        "start_page" => current_seq_desc.start_page = text.parse().unwrap(),
                        "gloss_name" => current_seq_desc.gloss_names.push(text.to_string()),
                        //"text" => current_text.text.push_str(text),
                        "words_per_page" => current_text.words_per_page.push_str(text),
                        _ => (), //println!("unknown tag: {}", this_tag),
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if let Ok(text) = e.decode()
                    && let Some(this_tag) = tags.last()
                {
                    match this_tag.as_ref() {
                        "name" => current_seq_desc.name.push_str(&text),
                        "start_page" => current_seq_desc.start_page = text.parse().unwrap(),
                        "gloss_name" => current_seq_desc.gloss_names.push(text.to_string()),
                        //"text" => current_text.text.push_str(&text),
                        "words_per_page" => current_text.words_per_page.push_str(&text),
                        _ => (), //println!("unknown tag: {}", this_tag),
                    }
                }
            }
            Ok(Event::End(e)) => {
                tags.pop();
                if b"text" == e.name().as_ref() {
                    texts.push(current_text.clone());
                    current_text = Default::default();
                }
            }
            Ok(Event::Eof) => break, // End of file
            Err(e) => panic!("Error at position {}: {:?}", reader.error_position(), e),
            _ => (), // Ignore other event types like comments, processing instructions, etc.
        }
        buf.clear(); // Clear buffer for the next event
    }
    current_seq_desc.arrowed_words = arrowed_words;
    current_seq_desc.texts = texts;
    current_seq_desc.no_blank_pages = no_blank_pages;
    Ok(current_seq_desc)
}

fn write_seq_desc_xml(seq_desc: &SequenceDescription) -> Result<String, quick_xml::Error> {
    use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
    use quick_xml::writer::Writer;
    use std::io::Cursor;

    let mut writer = Writer::new_with_indent(Cursor::new(Vec::new()), b' ', 2);

    let mut start = BytesStart::new("sequence_description");
    //only written when set, so existing files are unchanged
    if seq_desc.no_blank_pages {
        start.push_attribute(("no_blank_pages", "true"));
    }
    writer.write_event(Event::Start(start))?;
    writer
        .create_element("name")
        .write_text_content(BytesText::new(&seq_desc.name))?;
    writer
        .create_element("start_page")
        .write_text_content(BytesText::new(&seq_desc.start_page.to_string()))?;

    if !seq_desc.gloss_names.is_empty() {
        writer.write_event(Event::Start(BytesStart::new("glosses")))?;
    }
    for g in &seq_desc.gloss_names {
        writer
            .create_element("gloss_name")
            .write_text_content(BytesText::new(g))?;
    }
    if !seq_desc.gloss_names.is_empty() {
        writer.write_event(Event::End(BytesEnd::new("glosses")))?;
    }

    if !seq_desc.texts.is_empty() {
        writer.write_event(Event::Start(BytesStart::new("texts")))?;
    }

    for t in &seq_desc.texts {
        if t.start.is_none() && t.end.is_none() {
            writer
                .create_element("text")
                .with_attribute(("display", t.display.to_string().as_str()))
                .with_attribute(("file_name", t.text.as_str()))
                .write_inner_content(|writer| {
                    writer
                        .create_element("words_per_page")
                        .write_text_content(BytesText::new(&t.words_per_page))?;
                    Ok(())
                })?;
        } else if let Some(start) = t.start
            && t.end.is_none()
        {
            writer
                .create_element("text")
                .with_attribute(("display", t.display.to_string().as_str()))
                .with_attribute(("file_name", t.text.as_str()))
                .with_attribute(("start", start.to_string().as_str()))
                .write_inner_content(|writer| {
                    writer
                        .create_element("words_per_page")
                        .write_text_content(BytesText::new(&t.words_per_page))?;
                    Ok(())
                })?;
        } else if let Some(start) = t.start
            && let Some(end) = t.end
        {
            writer
                .create_element("text")
                .with_attribute(("display", t.display.to_string().as_str()))
                .with_attribute(("file_name", t.text.as_str()))
                .with_attribute(("start", start.to_string().as_str()))
                .with_attribute(("end", end.to_string().as_str()))
                .write_inner_content(|writer| {
                    writer
                        .create_element("words_per_page")
                        .write_text_content(BytesText::new(&t.words_per_page))?;
                    Ok(())
                })?;
        } else if t.start.is_none()
            && let Some(end) = t.end
        {
            writer
                .create_element("text")
                .with_attribute(("display", t.display.to_string().as_str()))
                .with_attribute(("file_name", t.text.as_str()))
                .with_attribute(("end", end.to_string().as_str()))
                .write_inner_content(|writer| {
                    writer
                        .create_element("words_per_page")
                        .write_text_content(BytesText::new(&t.words_per_page))?;
                    Ok(())
                })?;
        }
    }
    if !seq_desc.texts.is_empty() {
        writer.write_event(Event::End(BytesEnd::new("texts")))?;
    }

    if !seq_desc.arrowed_words.is_empty() {
        writer.write_event(Event::Start(BytesStart::new("arrowed_words")))?;
    }

    for a in &seq_desc.arrowed_words {
        writer
            .create_element("arrow")
            .with_attribute(("gloss_uuid", a.gloss_uuid.to_string().as_str()))
            .with_attribute(("word_uuid", a.word_uuid.to_string().as_str()))
            .write_empty()?;
    }
    if !seq_desc.arrowed_words.is_empty() {
        writer.write_event(Event::End(BytesEnd::new("arrowed_words")))?;
    }

    writer.write_event(Event::End(BytesEnd::new("sequence_description")))?;

    let result = writer.into_inner().into_inner();
    Ok(std::str::from_utf8(&result).unwrap().to_string())
}

//fonts used by the LaTeX export, included in the exported zip so doc.tex compiles as is
pub const IFAOGREC_TTF: &[u8] = include_bytes!("../IFAOGrec.ttf");
pub const IFAOGREC_BOLD_TTF: &[u8] = include_bytes!("../IFAOGrecBold.ttf");

/// Document format generated into an exported sequence zip
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFormat {
    #[default]
    Latex,
    Fodt,
    Typst,
}

impl ExportFormat {
    /// Parse "latex", "fodt" or "typst" (case-insensitive)
    pub fn from_name(name: &str) -> Option<ExportFormat> {
        match name.to_ascii_lowercase().as_str() {
            "latex" | "tex" => Some(ExportFormat::Latex),
            "fodt" => Some(ExportFormat::Fodt),
            "typst" | "typ" => Some(ExportFormat::Typst),
            _ => None,
        }
    }

    /// File name of the generated document inside the zip
    pub fn doc_name(&self) -> &'static str {
        match self {
            ExportFormat::Latex => "doc.tex",
            ExportFormat::Fodt => "doc.fodt",
            ExportFormat::Typst => "doc.typ",
        }
    }
}

/// The whole sequence as a document in the given format, as used by the exports
pub fn make_export_document(seq: &Sequence, format: ExportFormat) -> Option<String> {
    let gloss_occurrances = seq.process().ok()?;
    let doc_options = GlossPageOptions {
        filter_unique: true,
        filter_invisible: true,
        sort_key: true,
    };
    Some(match format {
        ExportFormat::Latex => seq.make_document(&gloss_occurrances, &ExportLatex {}, &doc_options),
        ExportFormat::Fodt => seq.make_document(&gloss_occurrances, &ExportFodt {}, &doc_options),
        ExportFormat::Typst => seq.make_document(&gloss_occurrances, &ExportTypst {}, &doc_options),
    })
}

/// PDF of the sequence: the Typst export compiled with the typst library
#[cfg(feature = "pdf")]
pub fn create_sequence_pdf(seq: &Sequence) -> Result<Vec<u8>, String> {
    let doc = make_export_document(seq, ExportFormat::Typst)
        .ok_or_else(|| String::from("Error processing sequence"))?;
    typstpdf::typst_to_pdf(&doc)
}

pub fn create_sequence_zip(seq: &Sequence, seq_file: &str) -> Option<Vec<u8>> {
    create_sequence_zip_with_format(seq, seq_file, ExportFormat::Latex)
}

/// Zip of the sequence xml, gloss xmls, text xmls, the document in the given format, and its fonts
pub fn create_sequence_zip_with_format(
    seq: &Sequence,
    seq_file: &str,
    format: ExportFormat,
) -> Option<Vec<u8>> {
    let doc = make_export_document(seq, format)?;
    write_sequence_zip(seq, seq_file, &[(format.doc_name(), doc.as_bytes())])
}

/// Zip of the sequence xml, gloss xmls, text xmls, the Typst document, the pdf compiled from it, and the fonts
#[cfg(feature = "pdf")]
pub fn create_sequence_pdf_zip(seq: &Sequence, seq_file: &str) -> Result<Vec<u8>, String> {
    let format = ExportFormat::Typst;
    let doc = make_export_document(seq, format)
        .ok_or_else(|| String::from("Error processing sequence"))?;
    let pdf = typstpdf::typst_to_pdf(&doc)?;
    write_sequence_zip(
        seq,
        seq_file,
        &[(format.doc_name(), doc.as_bytes()), ("doc.pdf", &pdf)],
    )
    .ok_or_else(|| String::from("Error writing zip"))
}

/// Zip of the sequence's xml files, the given documents (name, contents), and the fonts
fn write_sequence_zip(
    seq: &Sequence,
    seq_file: &str,
    documents: &[(&str, &[u8])],
) -> Option<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();

    // Sequence Description
    if let Ok(xml) = seq.sequence_description.to_xml() {
        let _ = zip.start_file(seq_file, options);
        let _ = zip.write_all(xml.as_bytes());
    }

    // Glosses
    for (i, gloss) in seq.glosses.iter().enumerate() {
        if i < seq.sequence_description.gloss_names.len()
            && let Ok(xml) = gloss.to_xml()
        {
            let name = &seq.sequence_description.gloss_names[i];
            let _ = zip.start_file(name, options);
            let _ = zip.write_all(xml.as_bytes());
        }
    }

    // Texts
    for (i, text) in seq.texts.iter().enumerate() {
        if i < seq.sequence_description.texts.len()
            && let Ok(xml) = text.to_xml()
        {
            let name = &seq.sequence_description.texts[i].text;
            let _ = zip.start_file(name, options);
            let _ = zip.write_all(xml.as_bytes());
        }
    }

    // Documents
    for (name, bytes) in documents {
        let _ = zip.start_file(*name, options);
        let _ = zip.write_all(bytes);
    }

    // Fonts used by the document
    for (name, bytes) in [
        ("IFAOGrec.ttf", IFAOGREC_TTF),
        ("IFAOGrecBold.ttf", IFAOGREC_BOLD_TTF),
    ] {
        let _ = zip.start_file(name, options);
        let _ = zip.write_all(bytes);
    }

    zip.finish().ok().map(|c| c.into_inner())
}

pub fn from_sequence_zip(zip_data: Vec<u8>, seq_file: &str) -> Result<Sequence, GlosserError> {
    let mut archive = ZipArchive::new(Cursor::new(zip_data))
        .map_err(|e| GlosserError::Other(format!("Zip error: {}", e)))?;

    let mut seq_desc_content = String::new();
    {
        let mut file = archive.by_name(seq_file).map_err(|_| {
            GlosserError::NotFound(format!("Sequence file {} not found in zip", seq_file))
        })?;
        file.read_to_string(&mut seq_desc_content)
            .map_err(|e| GlosserError::Other(format!("Error reading sequence file: {}", e)))?;
    }

    let seq_desc = SequenceDescription::from_xml(&seq_desc_content)
        .map_err(|e| GlosserError::Other(format!("Error parsing sequence XML: {}", e)))?;

    let mut glosses = Vec::new();
    for name in &seq_desc.gloss_names {
        let mut content = String::new();
        let mut file = archive
            .by_name(name)
            .map_err(|_| GlosserError::NotFound(format!("Gloss file {} not found in zip", name)))?;
        file.read_to_string(&mut content).map_err(|e| {
            GlosserError::Other(format!("Error reading gloss file {}: {}", name, e))
        })?;
        let gloss = Glosses::from_xml(&content)
            .map_err(|e| GlosserError::Other(format!("Error parsing gloss XML {}: {}", name, e)))?;
        glosses.push(gloss);
    }

    let mut texts = Vec::new();
    for text_desc in &seq_desc.texts {
        let name = &text_desc.text;
        let mut content = String::new();
        let mut file = archive
            .by_name(name)
            .map_err(|_| GlosserError::NotFound(format!("Text file {} not found in zip", name)))?;
        file.read_to_string(&mut content)
            .map_err(|e| GlosserError::Other(format!("Error reading text file {}: {}", name, e)))?;
        let text = Text::from_xml(&content, None, None)
            .map_err(|e| GlosserError::Other(format!("Error parsing text XML {}: {}", name, e)))?;
        texts.push(text);
    }

    if texts.is_empty() || glosses.is_empty() {
        return Err(GlosserError::NotFound(String::from(
            "text or gloss not found in zip",
        )));
    }

    Ok(Sequence {
        sequence_description: seq_desc,
        glosses,
        texts,
    })
}

#[cfg(feature = "morpheus")]
pub fn morpheus_lemmatize(word: &str) -> Vec<String> {
    let beta_word = betacode::converter::revert(word);
    let morphlib_path = Some("../morpheus-sys/morpheus/dist/stemlib");
    let mut lemmata = vec![];
    if let Some(res) = morpheus_check(&beta_word, morphlib_path) {
        // <dict>
        // <hdwd xml:lang="grc-x-beta">fe/rw</hdwd>
        // <pofs order="1">verb</pofs>
        // </dict>
        let binding = format!("<words>{}", res);
        //println!("{:?}", binding);
        let mut reader = Reader::from_str(&binding);
        reader.config_mut(); //.trim_text(true); // Trim whitespace from text nodes
        //reader.config_mut().trim_text(true); //we don't want this since it trims spaces around entities e.g. &lt;
        reader.config_mut().enable_all_checks(true);
        reader.config_mut().expand_empty_elements = true;

        let mut buf = Vec::new();

        let mut is_lemma = false;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) if b"hdwd" == e.name().as_ref() => {
                    is_lemma = true;
                }

                Ok(Event::GeneralRef(_e)) => {}
                Ok(Event::Text(e)) => {
                    if let Ok(text) = e.decode()
                        && is_lemma
                    {
                        lemmata.push(text.to_string());
                    }
                }
                Ok(Event::End(e)) if b"hdwd" == e.name().as_ref() => {
                    is_lemma = false;
                }

                Ok(Event::Eof) => break, // End of file
                Err(e) => panic!("Error at position {}: {:?}", reader.error_position(), e),
                _ => (), // Ignore other event types like comments, processing instructions, etc.
            }
            buf.clear(); // Clear buffer for the next event
        }
    }
    lemmata
}

/*
fn update_uuids(seq: &Sequence) {
    //make gloss hash of olduuid, newuuid
    //make word hash of olduuid, newuuid
    // go through all gloss, words (word,gloss), arroweds (word,gloss)
    // updating based on appropriate hash lookup
}
*/
#[cfg(test)]
mod tests {
    use super::*;
    use texts::{AppCrit, Footnote, read_text_xml, write_text_xml};

    fn get_filename_without_extension(full_path: &str) -> Option<&str> {
        use std::ffi::OsStr;
        use std::path::Path;
        let path = Path::new(full_path);
        path.file_stem() // Get the stem (filename without extension)
            .and_then(OsStr::to_str) // Convert OsStr to &str
    }

    #[test]
    fn citest_test_import() {
        let source_xml = r#"<TEI.2>
            <text lang="greek">
                <head>Θύρσις ἢ ᾠδή</head>
                <speaker>Θύρσις</speaker>
                <div subtype="chapter" n="1">
                    <div subtype="section" n="1">
                        <lb rend="displayNum" n="5" />αἴκα &apos; &lt; &gt; &quot; &amp; δ᾽ αἶγα λάβῃ τῆνος γέρας, ἐς τὲ καταρρεῖ
                        <pb/>
                        <l n="10">ὁσίου γὰρ ἀνδρὸς ὅσιος ὢν ἐτύγχανον</l>
                        <desc>This is a test.</desc>
                    </div>
                </div>
            </text>
        </TEI.2>"#;

        let text_struct = import::import_text(source_xml);
        assert!(text_struct.is_ok());

        let text_xml_string = text_struct.as_ref().unwrap().to_xml();
        assert!(text_xml_string.is_ok());

        //println!("text: {}", text_xml_string.unwrap());
        let r = text_struct.unwrap().words;
        assert_eq!(r.len(), 29);
        assert_eq!(r[0].word_type, WordType::WorkTitle);
        assert_eq!(r[1].word_type, WordType::Speaker);
        assert_eq!(r[2].word_type, WordType::Section);
        assert_eq!(r[2].word, "1.1");
        assert_eq!(r[3].word_type, WordType::VerseLine);
        assert_eq!(r[3].word, "5");
        assert_eq!(r[4].word_type, WordType::Word);
        // assert_eq!(
        //     r[10].gloss_uuid,
        //     Some(Uuid::parse_str("d8a70e71-f04b-430e-98da-359a98b12931").unwrap())
        // );
        // imported punctuation is typed by its spacing
        assert_eq!(r[16].word, ",");
        assert_eq!(r[16].word_type, WordType::PunctuationSpaceRight);
        let lt = r.iter().find(|w| w.word == "<").unwrap();
        assert_eq!(lt.word_type, WordType::PunctuationSpaceLeft);
        assert_eq!(r[20].word_type, WordType::PageBreak);
        assert_eq!(r[21].word_type, WordType::VerseLine);
        assert_eq!(r[21].word, "10");
        assert_eq!(r[28].word, "This is a test.");
        assert_eq!(r[28].word_type, WordType::Desc);
    }

    #[test]
    fn citest_test_read_write_gloss_xml_roundtrip() {
        let source_xml = r###"<glosses gloss_name="testgloss">
  <gloss uuid="f8d14d83-e5c8-4407-b3ad-d119887ea63d">
    <lemma>ψῡχρός, ψῡχρ, &apos; &lt; &gt; &quot; &amp; ψῡχρόν</lemma>
    <sort_key>ψυχροςψυχραψυχρον</sort_key>
    <def>cold, &apos; &lt; &gt; &quot; &amp; chilly</def>
    <pos>adjective</pos>
    <unit>0</unit>
    <note></note>
    <updated>2021-04-17 03:38:29</updated>
    <status>1</status>
    <updated_user></updated_user>
  </gloss>
  <gloss uuid="7b989de1-f161-46cb-8575-71762863ca45">
    <lemma>Νύμφη, Νύμφης, ἡ</lemma>
    <sort_key>Νυμφη, Νυμφης, η</sort_key>
    <def>minor goddess, especially of streams, pools and fountains</def>
    <pos>noun</pos>
    <unit>0</unit>
    <note></note>
    <updated>2021-04-07 19:44:48</updated>
    <status>1</status>
    <updated_user></updated_user>
  </gloss>
</glosses>"###;
        let gloss_struct = glosses::read_gloss_xml(source_xml);

        let expected_gloss_struct = Glosses {
            gloss_name: String::from("testgloss"),
            gloss: vec![
                Gloss {
                    uuid: Uuid::parse_str("f8d14d83-e5c8-4407-b3ad-d119887ea63d").unwrap(),
                    parent_id: None,
                    lemma: String::from("ψῡχρός, ψῡχρ\u{eb00}, ' < > \" & ψῡχρόν"),
                    sort_key: String::from("ψυχροςψυχραψυχρον"),
                    morpheus_key: None,
                    def: String::from("cold, ' < > \" & chilly"),
                    pos: String::from("adjective"),
                    unit: 0,
                    note: String::from(""),
                    updated: String::from("2021-04-17 03:38:29"),
                    status: 1,
                    updated_user: String::from(""),
                },
                Gloss {
                    uuid: Uuid::parse_str("7b989de1-f161-46cb-8575-71762863ca45").unwrap(),
                    parent_id: None,
                    lemma: String::from("Νύμφη, Νύμφης, ἡ"),
                    sort_key: String::from("Νυμφη, Νυμφης, η"),
                    morpheus_key: None,
                    def: String::from("minor goddess, especially of streams, pools and fountains"),
                    pos: String::from("noun"),
                    unit: 0,
                    note: String::from(""),
                    updated: String::from("2021-04-07 19:44:48"),
                    status: 1,
                    updated_user: String::from(""),
                },
            ],
        };

        let xml_string = glosses::write_gloss_xml(gloss_struct.as_ref().unwrap());

        assert_eq!(gloss_struct.unwrap(), expected_gloss_struct);
        assert_eq!(xml_string.unwrap(), source_xml);
    }

    #[test]
    fn citest_test_read_write_text_xml_roundtrip() {
        let source_xml = r###"<text text_name="ΥΠΕΡ ΤΟΥ ΕΡΑΤΟΣΘΕΝΟΥΣ ΦΟΝΟΥ ΑΠΟΛΟΓΙΑ">
  <words>
    <word uuid="46bc20ad-bb8d-486f-a61e-fa783f0d558a" type="Section">1</word>
    <word uuid="d8a70e71-f04b-430e-98da-359a98b12931" gloss_uuid="565de2e3-bf50-49b0-bf71-757ccf34080f" type="Word">Περὶ &apos; &lt; &gt; &quot; &amp;</word>
  </words>
  <appcrits>
    <appcrit word_uuid="cc402eca-165d-4af0-9514-4c57aee17bb7">1.4 ἀγανακτήσειε Η; οὐκ ἀγανακτείση P$^1$ -οίη P$^c$</appcrit>
    <appcrit word_uuid="8680e45e-f6e0-4c9d-aed4-d0deb9470b4f">2.1 ἡγοῖσθε (OCT, Carey); ἡγεῖσθαι P</appcrit>
  </appcrits>
</text>"###;
        let text_struct = read_text_xml(source_xml, None, None);

        let expected_text_struct = Text {
            text_name: String::from("ΥΠΕΡ ΤΟΥ ΕΡΑΤΟΣΘΕΝΟΥΣ ΦΟΝΟΥ ΑΠΟΛΟΓΙΑ"),
            words: vec![
                Word {
                    uuid: Uuid::parse_str("46bc20ad-bb8d-486f-a61e-fa783f0d558a").unwrap(),
                    gloss_uuid: None,
                    word_type: WordType::Section,
                    word: String::from("1"),
                },
                Word {
                    uuid: Uuid::parse_str("d8a70e71-f04b-430e-98da-359a98b12931").unwrap(),
                    gloss_uuid: Some(
                        Uuid::parse_str("565de2e3-bf50-49b0-bf71-757ccf34080f").unwrap(),
                    ),
                    word_type: WordType::Word,
                    word: String::from("Περὶ ' < > \" &"),
                },
            ],
            appcrits: Some(vec![
                AppCrit {
                    word_uuid: Uuid::parse_str("cc402eca-165d-4af0-9514-4c57aee17bb7").unwrap(),
                    entry: String::from("1.4 ἀγανακτήσειε Η; οὐκ ἀγανακτείση P$^1$ -οίη P$^c$"),
                },
                AppCrit {
                    word_uuid: Uuid::parse_str("8680e45e-f6e0-4c9d-aed4-d0deb9470b4f").unwrap(),
                    entry: String::from("2.1 ἡγοῖσθε (OCT, Carey); ἡγεῖσθαι P"),
                },
            ]),
            dialect_note: None,
            footnotes: vec![],
            // words_per_page: String::from(
            //     "154, 151, 137, 72, 121, 63, 85, 107, 114, 142, 109, 79, 82, 81, 122, 99, 86, 110, 112, 151, 140, 99, 71, 117, 114, 1",
            // ),
        };

        let xml_string = write_text_xml(text_struct.as_ref().unwrap());

        assert_eq!(text_struct.unwrap(), expected_text_struct);
        assert_eq!(xml_string.unwrap(), source_xml);
    }

    #[test]
    fn citest_test_read_write_text_xml_notes_roundtrip() {
        //dialect notes and footnotes are not used by the app yet but must survive a read/write
        let source_xml = r###"<text text_name="Anaxagoras, fragment 12">
  <dialectnote>DIALECT NOTE: Ionic &apos; &lt; &gt; &quot; &amp;
1. a second line</dialectnote>
  <words>
    <word uuid="46bc20ad-bb8d-486f-a61e-fa783f0d558a" type="WorkTitle">Anaxagoras, fragment 12</word>
    <word uuid="d8a70e71-f04b-430e-98da-359a98b12931" type="Word">τὰ</word>
  </words>
  <footnote n="1" uuid="d8a70e71-f04b-430e-98da-359a98b12931">τοῦτο μέν &amp; τοῦτο δέ</footnote>
  <footnote n="2" uuid="">cannot be placed</footnote>
</text>"###;
        let text_struct = read_text_xml(source_xml, None, None).unwrap();
        assert_eq!(text_struct.words.len(), 2);
        assert_eq!(
            text_struct.dialect_note.as_deref(),
            Some("DIALECT NOTE: Ionic ' < > \" &\n1. a second line")
        );
        assert_eq!(
            text_struct.footnotes,
            vec![
                Footnote {
                    n: String::from("1"),
                    word_uuid: Some(
                        Uuid::parse_str("d8a70e71-f04b-430e-98da-359a98b12931").unwrap()
                    ),
                    entry: String::from("τοῦτο μέν & τοῦτο δέ"),
                },
                Footnote {
                    n: String::from("2"),
                    word_uuid: None,
                    entry: String::from("cannot be placed"),
                },
            ]
        );
        assert_eq!(write_text_xml(&text_struct).unwrap(), source_xml);
    }

    #[test]
    fn citest_test_read_write_text_xml_start_end() {
        let source_xml = r###"<text text_name="ΥΠΕΡ ΤΟΥ ΕΡΑΤΟΣΘΕΝΟΥΣ ΦΟΝΟΥ ΑΠΟΛΟΓΙΑ">
  <words>
    <word uuid="46bc20ad-bb8d-486f-a61e-fa783f0d558a" type="Section">1</word>
    <word uuid="d8a70e71-f04b-430e-98da-359a98b12931" gloss_uuid="565de2e3-bf50-49b0-bf71-757ccf34080f" type="Word">Περὶ</word>
    <word uuid="a8517e23-fc53-4d76-8d0d-09a3e3f571eb" gloss_uuid="836f72d8-c327-4587-a194-5e6b4dba33cc" type="Word">πολλοῦ</word>
    <word uuid="ad7cc3b1-aa7e-49a8-b1b6-034e8bcb318f" gloss_uuid="cdb183fe-4fa0-48e5-bcff-e00a2e41f8b8" type="Word">ἂν</word>
    <word uuid="1eba6d85-41e9-4fee-b76d-2301908a76b7" gloss_uuid="bb5502e9-a181-4633-abdd-f74c8dcd8360" type="Word">ποιησαίμην</word>
  </words>
  <appcrits>
    <appcrit word_uuid="cc402eca-165d-4af0-9514-4c57aee17bb7">1.4 ἀγανακτήσειε Η; οὐκ ἀγανακτείση P$^1$ -οίη P$^c$</appcrit>
    <appcrit word_uuid="8680e45e-f6e0-4c9d-aed4-d0deb9470b4f">2.1 ἡγοῖσθε (OCT, Carey); ἡγεῖσθαι P</appcrit>
  </appcrits>
</text>"###;
        let text_struct = read_text_xml(
            source_xml,
            Some(Uuid::parse_str("a8517e23-fc53-4d76-8d0d-09a3e3f571eb").unwrap()),
            Some(Uuid::parse_str("ad7cc3b1-aa7e-49a8-b1b6-034e8bcb318f").unwrap()),
        );

        let expected_text_struct = Text {
            text_name: String::from("ΥΠΕΡ ΤΟΥ ΕΡΑΤΟΣΘΕΝΟΥΣ ΦΟΝΟΥ ΑΠΟΛΟΓΙΑ"),
            words: vec![
                Word {
                    uuid: Uuid::parse_str("a8517e23-fc53-4d76-8d0d-09a3e3f571eb").unwrap(),
                    gloss_uuid: Some(
                        Uuid::parse_str("836f72d8-c327-4587-a194-5e6b4dba33cc").unwrap(),
                    ),
                    word_type: WordType::Word,
                    word: String::from("πολλοῦ"),
                },
                Word {
                    uuid: Uuid::parse_str("ad7cc3b1-aa7e-49a8-b1b6-034e8bcb318f").unwrap(),
                    gloss_uuid: Some(
                        Uuid::parse_str("cdb183fe-4fa0-48e5-bcff-e00a2e41f8b8").unwrap(),
                    ),
                    word_type: WordType::Word,
                    word: String::from("ἂν"),
                },
            ],
            appcrits: Some(vec![
                AppCrit {
                    word_uuid: Uuid::parse_str("cc402eca-165d-4af0-9514-4c57aee17bb7").unwrap(),
                    entry: String::from("1.4 ἀγανακτήσειε Η; οὐκ ἀγανακτείση P$^1$ -οίη P$^c$"),
                },
                AppCrit {
                    word_uuid: Uuid::parse_str("8680e45e-f6e0-4c9d-aed4-d0deb9470b4f").unwrap(),
                    entry: String::from("2.1 ἡγοῖσθε (OCT, Carey); ἡγεῖσθαι P"),
                },
            ]),
            dialect_note: None,
            footnotes: vec![],
        };
        assert_eq!(text_struct.unwrap(), expected_text_struct);
    }

    #[test]
    fn citest_test_read_write_seq_desc_xml_roundtrip() {
        let source_xml = r###"<sequence_description>
  <name>LGI - UPPER LEVEL GREEK &apos; &lt; &gt; &quot; &amp;</name>
  <start_page>24</start_page>
  <glosses>
    <gloss_name>glosses.xml</gloss_name>
  </glosses>
  <texts>
    <text display="false" file_name="hq.xml">
      <words_per_page>100, 200</words_per_page>
    </text>
    <text display="false" file_name="ion.xml">
      <words_per_page>300, 400</words_per_page>
    </text>
    <text display="true" file_name="ajax.xml">
      <words_per_page>500, 600</words_per_page>
    </text>
  </texts>
  <arrowed_words>
    <arrow gloss_uuid="da684ef2-94eb-4fcd-8967-b2483c9cf0fa" word_uuid="a6bd2ba8-7a42-47ed-9529-747ca37389f8"/>
    <arrow gloss_uuid="dc090991-55dd-4396-9309-1a5e4a5f59b8" word_uuid="3b9e30ba-df58-48c5-8e24-31bbdcb81d18"/>
  </arrowed_words>
</sequence_description>"###;
        let seq_desc_struct = read_seq_desc_xml(source_xml);

        let expected_seq_desc_struct = SequenceDescription {
            name: String::from("LGI - UPPER LEVEL GREEK ' < > \" &"),
            start_page: 24,
            no_blank_pages: false,
            gloss_names: vec![String::from("glosses.xml")],
            texts: vec![
                TextDescription {
                    display: false,
                    text: String::from("hq.xml"),
                    words_per_page: String::from("100, 200"),
                    start: None,
                    end: None,
                },
                TextDescription {
                    display: false,
                    text: String::from("ion.xml"),
                    words_per_page: String::from("300, 400"),
                    start: None,
                    end: None,
                },
                TextDescription {
                    display: true,
                    text: String::from("ajax.xml"),
                    words_per_page: String::from("500, 600"),
                    start: None,
                    end: None,
                },
            ],
            arrowed_words: vec![
                GlossArrow {
                    word_uuid: Uuid::parse_str("a6bd2ba8-7a42-47ed-9529-747ca37389f8").unwrap(),
                    gloss_uuid: Uuid::parse_str("da684ef2-94eb-4fcd-8967-b2483c9cf0fa").unwrap(),
                },
                GlossArrow {
                    word_uuid: Uuid::parse_str("3b9e30ba-df58-48c5-8e24-31bbdcb81d18").unwrap(),
                    gloss_uuid: Uuid::parse_str("dc090991-55dd-4396-9309-1a5e4a5f59b8").unwrap(),
                },
            ],
        };

        let xml_string = write_seq_desc_xml(seq_desc_struct.as_ref().unwrap());

        assert_eq!(seq_desc_struct.unwrap(), expected_seq_desc_struct);
        assert_eq!(xml_string.unwrap(), source_xml);
    }

    /*
    #[tokio::test]
    async fn postgres_import_test() {
        let (client, connection) =
            tokio_postgres::connect("host=localhost user=jwm password=1234 dbname=hc", NoTls)
                .await
                .unwrap();

        // The connection object handles the communication with the database.
        // It needs to be spawned on its own task to run concurrently.
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                eprintln!("connection error: {}", e);
            }
        });

        // Execute a simple query to retrieve a string.
        let rows = client
            .query("SELECT $1::TEXT", &[&"hello world from tokio-postgres"])
            .await
            .unwrap();

        create_tables(&client);
    }
    */

    #[test]
    fn citest_test_data() {
        let glosses = vec![
            Gloss {
                uuid: Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap(),
                parent_id: None,
                lemma: String::from("ἄγω"),
                sort_key: String::from("αγω"),
                morpheus_key: None,
                def: String::from("blah gloss"),
                pos: String::from("verb"),
                unit: 8,
                note: String::from(""),
                updated: String::from(""),
                status: 1,
                updated_user: String::from(""),
            },
            Gloss {
                uuid: Uuid::parse_str("7cb7721c-c992-4178-84ce-8660d0d0e355").unwrap(),
                parent_id: None,
                lemma: String::from("γαμέω"),
                sort_key: String::from("γαμεω"),
                morpheus_key: None,
                def: String::from("blah gloss"),
                pos: String::from("verb"),
                unit: 8,
                note: String::from(""),
                updated: String::from(""),
                status: 1,
                updated_user: String::from(""),
            },
            Gloss {
                uuid: Uuid::parse_str("0a2151b4-39a0-4b37-8ac8-72ea6252a1ab").unwrap(),
                parent_id: None,
                lemma: String::from("βλάπτω"),
                sort_key: String::from("βλαπτω"),
                morpheus_key: None,
                def: String::from("blah gloss"),
                pos: String::from("verb"),
                unit: 8,
                note: String::from(""),
                updated: String::from(""),
                status: 1,
                updated_user: String::from(""),
            },
        ];

        let words = vec![
            Word {
                uuid: Uuid::parse_str("8b8eb16b-5d74-4dc7-bce1-9d561e40d60f").unwrap(),
                word: String::from("βλάπτει"),
                gloss_uuid: Some(Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap()),
                word_type: WordType::Word,
            },
            Word {
                uuid: Uuid::parse_str("7b6e9cf3-288f-4d40-b026-13f9544a9434").unwrap(),
                word: String::from("γαμεῖ"),
                gloss_uuid: Some(Uuid::parse_str("7cb7721c-c992-4178-84ce-8660d0d0e355").unwrap()),
                word_type: WordType::Word,
            },
            Word {
                uuid: Uuid::parse_str("f0d558ba-af7a-4224-867f-bc126f5ab9c7").unwrap(),
                word: String::from("ἄγει"),
                gloss_uuid: Some(Uuid::parse_str("0a2151b4-39a0-4b37-8ac8-72ea6252a1ab").unwrap()),
                word_type: WordType::Word,
            },
        ];

        let sequence = SequenceDescription {
            name: String::from("SGI"),
            start_page: 3,
            no_blank_pages: false,
            gloss_names: vec![String::from("H&Qplus")],
            arrowed_words: vec![
                GlossArrow {
                    word_uuid: Uuid::parse_str("8b8eb16b-5d74-4dc7-bce1-9d561e40d60f").unwrap(),
                    gloss_uuid: Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap(),
                },
                GlossArrow {
                    word_uuid: Uuid::parse_str("7b6e9cf3-288f-4d40-b026-13f9544a9434").unwrap(),
                    gloss_uuid: Uuid::parse_str("7cb7721c-c992-4178-84ce-8660d0d0e355").unwrap(),
                },
                GlossArrow {
                    word_uuid: Uuid::parse_str("f0d558ba-af7a-4224-867f-bc126f5ab9c7").unwrap(),
                    gloss_uuid: Uuid::parse_str("0a2151b4-39a0-4b37-8ac8-72ea6252a1ab").unwrap(),
                },
            ],
            texts: vec![
                TextDescription {
                    display: true,
                    text: String::from("abc.xml"),
                    words_per_page: String::from(""),
                    start: None,
                    end: None,
                },
                TextDescription {
                    display: true,
                    text: String::from("def.xml"),
                    words_per_page: String::from(""),
                    start: None,
                    end: None,
                },
            ],
        };

        let mut glosses_hash = HashMap::default();
        for g in &glosses {
            glosses_hash.insert(g.uuid, g);
        }

        let mut arrowed_words_hash = HashMap::default();
        for s in sequence.arrowed_words.clone() {
            arrowed_words_hash.insert(s.word_uuid, s.gloss_uuid);
        }

        let text = Text {
            text_name: String::from(""),
            words,
            appcrits: Some(vec![]),
            dialect_note: None,
            footnotes: vec![],
        };

        let seq = Sequence {
            sequence_description: sequence,
            texts: vec![text],
            glosses: vec![],
        };

        let v = seq.verify(&arrowed_words_hash, &glosses_hash);
        assert!(v.is_ok());
    }

    #[test]
    fn citest_test_data_dup_arrowed_word() {
        let glosses = vec![
            Gloss {
                uuid: Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap(),
                parent_id: None,
                lemma: String::from("ἄγω"),
                sort_key: String::from("αγω"),
                morpheus_key: None,
                def: String::from("blah gloss"),
                pos: String::from("verb"),
                unit: 8,
                note: String::from(""),
                updated: String::from(""),
                status: 1,
                updated_user: String::from(""),
            },
            Gloss {
                uuid: Uuid::parse_str("7cb7721c-c992-4178-84ce-8660d0d0e355").unwrap(),
                parent_id: None,
                lemma: String::from("γαμέω"),
                sort_key: String::from("γαμεω"),
                morpheus_key: None,
                def: String::from("blah gloss"),
                pos: String::from("verb"),
                unit: 8,
                note: String::from(""),
                updated: String::from(""),
                status: 1,
                updated_user: String::from(""),
            },
            Gloss {
                uuid: Uuid::parse_str("0a2151b4-39a0-4b37-8ac8-72ea6252a1ab").unwrap(),
                parent_id: None,
                lemma: String::from("βλάπτω"),
                sort_key: String::from("βλαπτω"),
                morpheus_key: None,
                def: String::from("blah gloss"),
                pos: String::from("verb"),
                unit: 8,
                note: String::from(""),
                updated: String::from(""),
                status: 1,
                updated_user: String::from(""),
            },
        ];

        let words = vec![
            Word {
                uuid: Uuid::parse_str("8b8eb16b-5d74-4dc7-bce1-9d561e40d60f").unwrap(),
                word: String::from("βλάπτει"),
                gloss_uuid: Some(Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap()),
                word_type: WordType::Word,
            },
            Word {
                uuid: Uuid::parse_str("7b6e9cf3-288f-4d40-b026-13f9544a9434").unwrap(),
                word: String::from("γαμεῖ"),
                gloss_uuid: Some(Uuid::parse_str("7cb7721c-c992-4178-84ce-8660d0d0e355").unwrap()),
                word_type: WordType::Word,
            },
            Word {
                uuid: Uuid::parse_str("f0d558ba-af7a-4224-867f-bc126f5ab9c7").unwrap(),
                word: String::from("ἄγει"),
                gloss_uuid: Some(Uuid::parse_str("0a2151b4-39a0-4b37-8ac8-72ea6252a1ab").unwrap()),
                word_type: WordType::Word,
            },
        ];

        let sequence = SequenceDescription {
            name: String::from("SGI"),
            start_page: 3,
            no_blank_pages: false,
            gloss_names: vec![String::from("H&Qplus")],
            arrowed_words: vec![
                GlossArrow {
                    word_uuid: Uuid::parse_str("8b8eb16b-5d74-4dc7-bce1-9d561e40d60f").unwrap(),
                    gloss_uuid: Uuid::parse_str("67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap(),
                },
                GlossArrow {
                    word_uuid: Uuid::parse_str("8b8eb16b-5d74-4dc7-bce1-9d561e40d60f").unwrap(),
                    gloss_uuid: Uuid::parse_str("7cb7721c-c992-4178-84ce-8660d0d0e355").unwrap(),
                },
                GlossArrow {
                    word_uuid: Uuid::parse_str("f0d558ba-af7a-4224-867f-bc126f5ab9c7").unwrap(),
                    gloss_uuid: Uuid::parse_str("0a2151b4-39a0-4b37-8ac8-72ea6252a1ab").unwrap(),
                },
            ],
            texts: vec![
                TextDescription {
                    display: true,
                    text: String::from("abc.xml"),
                    words_per_page: String::from(""),
                    start: None,
                    end: None,
                },
                TextDescription {
                    display: true,
                    text: String::from("def.xml"),
                    words_per_page: String::from(""),
                    start: None,
                    end: None,
                },
            ],
        };

        let mut glosses_hash = HashMap::default();
        for g in &glosses {
            glosses_hash.insert(g.uuid, g);
        }

        let mut arrowed_words_hash = HashMap::default();
        for s in sequence.arrowed_words.clone() {
            arrowed_words_hash.insert(s.word_uuid, s.gloss_uuid);
        }

        let text = Text {
            text_name: String::from(""),
            words,
            appcrits: Some(vec![]),
            dialect_note: None,
            footnotes: vec![],
        };

        let seq = Sequence {
            sequence_description: sequence,
            texts: vec![text],
            glosses: vec![],
        };

        let v = seq.verify(&arrowed_words_hash, &glosses_hash);
        assert_eq!(
            v,
            Err(GlosserError::ArrowedWordTwice(String::from(
                "duplicate word_id in arrowed words 8b8eb16b-5d74-4dc7-bce1-9d561e40d60f"
            )))
        );
    }

    /*********** */
    //these tests read or write local files

    #[test]
    fn citest_import_punctuation_types() {
        let render = |xml: &str| {
            let words = import::import_text(xml).unwrap().words;
            let mut prev_space_right = false;
            let mut res = String::new();
            for w in &words {
                if w.word_type == WordType::VerseLine {
                    res.push_str(" / ");
                    prev_space_right = false;
                } else if w.word_type.is_word_or_punctuation() {
                    res.push_str(texts::space_before(w, &mut prev_space_right));
                    res.push_str(&w.word);
                }
            }
            (res, words)
        };
        let tei = |body: &str| format!(r#"<TEI.2><text lang="greek">{}</text></TEI.2>"#, body);

        // the source spacing decides ambiguous marks; commas, brackets, and dashes are fixed
        let (res, words) = render(&tei(
            r#"<p>λέγει· "Ξεῖνε, (τοσαύ-την) ἦ ὅμως †τρία† μὲν" καὶ δ’ αὐτῷ — ἔφη...</p>"#,
        ));
        assert_eq!(
            res,
            r#"λέγει· "Ξεῖνε, (τοσαύ-την) ἦ ὅμως †τρία† μὲν" καὶ δ’ αὐτῷ—ἔφη..."#
        );
        let type_of = |s: &str| words.iter().find(|w| w.word == s).unwrap().word_type;
        assert_eq!(type_of("-"), WordType::PunctuationNoSpace);
        assert_eq!(type_of("—"), WordType::PunctuationNoSpace);
        assert_eq!(type_of("’"), WordType::PunctuationSpaceRight);
        assert!(words.iter().all(|w| w.word_type != WordType::Punctuation));

        // spaces on both sides decide nothing, so the words around the mark do:
        // quotation marks pair up, and a breathing split off a capital joins it
        let (res, _) = render(&tei(
            r#"<p>οἱ ποιηταὶ " βαρβάρων ἄρχειν εἰκός " , ὡς τῇ " Ἡρῃ ἔδεε .</p>"#,
        ));
        assert_eq!(
            res,
            r#"οἱ ποιηταὶ "βαρβάρων ἄρχειν εἰκός", ὡς τῇ "Ἡρῃ ἔδεε."#
        );

        // a hyphen ending a verse line joins the first part of the word; one before a
        // word with a breathing (the start of a new word) is a dash
        let (res, _) = render(&tei(
            r#"<l n="1">εἰ τόδ' αὐ -</l><l n="2">τῷ φίλον - ἔδοξε</l>"#,
        ));
        assert_eq!(res, " / εἰ τόδ' αὐ- / τῷ φίλον - ἔδοξε");
    }

    #[test]
    fn citest_punctuation_spacing() {
        use texts::{punctuation_type, space_before};
        let word = |t: WordType, s: &str| Word {
            uuid: Uuid::new_v4(),
            gloss_uuid: None,
            word_type: t,
            word: s.to_string(),
        };
        let render = |words: &[Word]| {
            let mut prev_space_right = false;
            words
                .iter()
                .map(|w| format!("{}{}", space_before(w, &mut prev_space_right), w.word))
                .collect::<String>()
        };
        use WordType as T;
        let words = [
            word(T::Word, "λέγει"),
            word(T::PunctuationSpaceRight, "·"),
            word(T::PunctuationSpaceLeft, "\""),
            word(T::Word, "Ὦ"),
            word(T::Word, "βασιλεῦ"),
            word(T::PunctuationSpaceRight, "\""),
            word(T::PunctuationSpaceLeft, "("),
            word(T::Word, "τοσαύ"),
            word(T::PunctuationNoSpace, "-"),
            word(T::Word, "την"),
            word(T::PunctuationSpaceRight, ")"),
            word(T::PunctuationNoSpace, "—"),
            word(T::Word, "καὶ"),
        ];
        assert_eq!(render(&words), "λέγει· \"Ὦ βασιλεῦ\" (τοσαύ-την)—καὶ");

        // the older Punctuation type is spaced by its text
        let legacy = [
            word(T::Word, "ἔφη"),
            word(T::Punctuation, ","),
            word(T::Punctuation, "["),
            word(T::Word, "καὶ"),
            word(T::Punctuation, "]"),
            word(T::Punctuation, ".’"),
            word(T::Punctuation, "—"),
            word(T::Word, "ἢ"),
            word(T::Punctuation, "..."),
            word(T::Word, "οὐ"),
        ];
        assert_eq!(render(&legacy), "ἔφη, [καὶ].’—ἢ ... οὐ");

        assert_eq!(punctuation_type(","), T::PunctuationSpaceRight);
        assert_eq!(punctuation_type("\u{0387}\""), T::PunctuationSpaceRight);
        assert_eq!(punctuation_type(".»"), T::PunctuationSpaceRight);
        assert_eq!(punctuation_type("<"), T::PunctuationSpaceLeft);
        assert_eq!(punctuation_type("—"), T::PunctuationNoSpace);
        assert_eq!(punctuation_type("..."), T::PunctuationSpaceBoth);

        // the new types round trip through their xml names
        for t in [
            T::PunctuationSpaceLeft,
            T::PunctuationSpaceRight,
            T::PunctuationSpaceBoth,
            T::PunctuationNoSpace,
        ] {
            assert_eq!(t.to_string().parse::<WordType>(), Ok(t));
            assert!(t.is_punctuation() && t.is_word_or_punctuation());
        }
        assert!(!T::Section.is_word_or_punctuation());
    }

    #[test]
    fn test_width() {
        //let s = "νόμοι κελεύουσι τοὺς τὰ τοιαῦτα πράττοντας, οὐκ εἰσαρπασθεὶς ἐκ τῆς ὁδοῦ, οὐδ’ ἐπὶ τὴν ἑστίαν";
        //let s = "πλήττω, -πλήξω, -ἐπλήξα, πέπληγα, πέπληγμαι,";
        let s = "ward off (+ acc.) from (someone, in dat.);";
        let w = lines::get_width(s);
        println!("width: {}", w);
    }

    #[cfg(feature = "morpheus")]
    #[test]
    fn morpheus_lemmatize_test() {
        let word = "μῆνιν";
        let a = morpheus_lemmatize(word);
        assert_eq!(a, vec![String::from("mh=nis")]);
    }

    #[cfg(feature = "morpheus")]
    #[test]
    fn morpheus_check_word() {
        let input = String::from("μῆνιν ἄειδε θεὰ Πηληϊάδεω Ἀχιλῆος");
        let output = String::from("mh=nin a)/eide qea\\ *phlhi+a/dew *a)xilh=os");
        let result = betacode::converter::revert(input);
        assert_eq!(result, output);

        let input = String::from("φέρω");
        let my_string = betacode::converter::revert(input);
        //let my_string = "fe/rw";

        //let morphlib_path = None; //or e.g.: Some("morpheus/dist/stemlib");
        let morphlib_path = Some("../morpheus-sys/morpheus/dist/stemlib");
        let res = morpheus_check(&my_string, morphlib_path);

        assert_eq!(
            res.unwrap(),
            String::from(
                r##"<word>
<form xml:lang="grc-x-beta">fe/rw</form>
<entry>
<dict>
<hdwd xml:lang="grc-x-beta">fe/rw</hdwd>
<pofs order="1">verb</pofs>
</dict>
<infl>
<term xml:lang="grc-x-beta"><stem>fer</stem><suff>w</suff></term>
<pofs order="1">verb</pofs>
<mood>subjunctive</mood>
<num>singular</num>
<pers>1st</pers>
<tense>present</tense>
<voice>active</voice>
<stemtype>w_stem</stemtype>
</infl>
<infl>
<term xml:lang="grc-x-beta"><stem>fer</stem><suff>w</suff></term>
<pofs order="1">verb</pofs>
<mood>indicative</mood>
<num>singular</num>
<pers>1st</pers>
<tense>present</tense>
<voice>active</voice>
<stemtype>w_stem</stemtype>
</infl>
</entry>
</word>
</words>
"##
            )
        );
    }

    #[test]
    fn save_xml() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let res = seq.unwrap().to_xml("../gkvocab_data2", "testsequence2.xml");
        assert!(res.is_ok());
    }

    #[test]
    fn get_glosses() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());
        let mut seq = seq.unwrap();
        let r = seq.get_glosses("βε", 3);
        assert!(!r.0.is_empty());
        println!("res {:?}", r);

        // glosses sharing a sort key must all be returned
        let edit = update::GlossEdit {
            lemma: "πλήν",
            sort_key: "πλην",
            pos: "prep",
            def: "except",
            note: "",
        };
        let a = seq
            .add_gloss(&edit, "2026-11-29 00:00:00", "tester")
            .unwrap();
        let b = seq
            .add_gloss(&edit, "2026-11-29 00:00:00", "tester")
            .unwrap();
        let (res, selected) = seq.get_glosses("πλην", 50);
        let ids: Vec<Uuid> = res.iter().map(|g| g.uuid).collect();
        assert!(ids.contains(&a) && ids.contains(&b));
        // the data may already hold πλήν glosses; any gloss with the searched sort key may be selected
        let selected = res.iter().find(|g| Some(g.uuid) == selected).unwrap();
        assert_eq!(selected.sort_key, "πλην");
    }

    #[test]
    fn citest_escape_html() {
        assert_eq!(
            escape_html(r#"<script>a&b "c" 'd'</script>"#),
            "&lt;script&gt;a&amp;b &quot;c&quot; &#39;d&#39;&lt;/script&gt;"
        );
        assert_eq!(escape_html("δ'"), "δ&#39;");
        assert_eq!(
            escape_html_allow_basic("holy <i>(+ gen.)</i> H & Q <b>x</b>"),
            "holy <i>(+ gen.)</i> H &amp; Q <b>x</b>"
        );
        assert_eq!(
            escape_html_allow_basic("<i>a <b>b</b></i>"),
            "<i>a <b>b</b></i>"
        );
        // anything else, or badly nested basic tags, is escaped
        assert_eq!(
            escape_html_allow_basic("<i onclick=x>a</i><img src=x>"),
            "&lt;i onclick=x&gt;a&lt;/i&gt;&lt;img src=x&gt;"
        );
        assert_eq!(escape_html_allow_basic("<i>open"), "&lt;i&gt;open");
        assert_eq!(
            escape_html_allow_basic("<i><b>x</i></b>"),
            "&lt;i&gt;&lt;b&gt;x&lt;/i&gt;&lt;/b&gt;"
        );
        assert_eq!(escape_html_allow_basic("</i>"), "&lt;/i&gt;");

        // the existing glosses keep their italics
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        let fallbacks: Vec<&str> = seq
            .glosses
            .iter()
            .flat_map(|g| &g.gloss)
            .flat_map(|g| [g.lemma.as_str(), g.pos.as_str(), g.def.as_str()])
            .filter(|s| s.contains("<i>") || s.contains("<b>"))
            .filter(|s| !escape_html_allow_basic(s).contains("<"))
            .collect();
        assert!(fallbacks.is_empty(), "badly nested tags: {:?}", fallbacks);
    }

    #[test]
    fn citest_insert_delete_word_last_page_count() {
        let mut seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        let pages_of = |s: &Sequence, t: usize| -> Vec<usize> {
            s.sequence_description.texts[t]
                .words_per_page
                .split(',')
                .filter_map(|p| p.trim().parse::<usize>().ok())
                .collect()
        };
        // the last page holds the rest of the text: its count should always match what is on it
        let last_count_ok = |s: &Sequence, t: usize| {
            let p = pages_of(s, t);
            p[p.len() - 1] == s.texts[t].words.len() - p[..p.len() - 1].iter().sum::<usize>()
        };
        let t = (0..seq.texts.len())
            .find(|&t| seq.sequence_description.texts[t].display && pages_of(&seq, t).len() > 1)
            .unwrap();
        let pages = pages_of(&seq, t);
        // a stale last-page count is put right by the next edit on that page
        let mut stale = pages.clone();
        *stale.last_mut().unwrap() += 7;
        seq.sequence_description.texts[t].words_per_page =
            stale.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(",");

        let len = seq.texts[t].words.len();
        let target = seq.texts[t].words[len - 2].uuid;
        let page = seq.get_page_for_word(target);
        let first_word_page = seq.get_page_for_word(seq.texts[t].words[0].uuid);

        let new_id = seq.insert_word(target, true, "τεστ", WordType::Word).unwrap();
        assert_eq!(seq.get_page_for_word(new_id), page);
        assert_eq!(pages_of(&seq, t)[..pages.len() - 1], pages[..pages.len() - 1]);
        assert!(last_count_ok(&seq, t));

        seq.delete_word(new_id).unwrap();
        seq.delete_word(target).unwrap();
        assert_eq!(seq.texts[t].words.len(), len - 1);
        assert_eq!(pages_of(&seq, t)[..pages.len() - 1], pages[..pages.len() - 1]);
        assert!(last_count_ok(&seq, t));
        assert_eq!(seq.get_page_for_word(seq.texts[t].words[0].uuid), first_word_page);
        assert!(
            seq.verify(&seq.make_arrowed_words_hash(), &seq.make_glosses_hash())
                .is_ok()
        );
    }

    #[test]
    fn citest_insert_update_delete_word() {
        let orig = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        let mut seq = orig.clone();
        let pages_of = |s: &Sequence, t: usize| -> Vec<usize> {
            s.sequence_description.texts[t]
                .words_per_page
                .split(',')
                .filter_map(|p| p.trim().parse::<usize>().ok())
                .collect()
        };
        // a displayed text with at least two pages
        let t = (0..seq.texts.len())
            .find(|&t| seq.sequence_description.texts[t].display && pages_of(&seq, t).len() > 2)
            .unwrap();
        let pages = pages_of(&seq, t);
        assert!(pages[0] > 2);
        let target = seq.texts[t].words[1].uuid;
        let next_page_first = seq.texts[t].words[pages[0]].uuid;
        let target_page = seq.get_page_for_word(target);
        let next_page = seq.get_page_for_word(next_page_first);

        // insert after the target: same page, later pages don't move
        let new_id = seq
            .insert_word(target, true, " τεστ ", WordType::Word)
            .unwrap();
        assert_eq!(seq.texts[t].words[2].uuid, new_id);
        assert_eq!(seq.texts[t].words[2].word, "τεστ");
        assert_eq!(seq.get_page_for_word(new_id), target_page);
        assert_eq!(seq.get_page_for_word(next_page_first), next_page);
        assert_eq!(pages_of(&seq, t)[0], pages[0] + 1);
        assert!(
            seq.verify(&seq.make_arrowed_words_hash(), &seq.make_glosses_hash())
                .is_ok()
        );

        // insert before the first word of the next page stays on the next page
        let before = seq
            .insert_word(next_page_first, false, ",", WordType::Punctuation)
            .unwrap();
        assert_eq!(seq.get_page_for_word(before), next_page);
        assert_eq!(pages_of(&seq, t)[0], pages[0] + 1);
        seq.delete_word(before).unwrap();

        seq.update_word(new_id, "1.2", WordType::Section).unwrap();
        assert_eq!(seq.texts[t].words[2].word_type, WordType::Section);
        assert!(matches!(
            seq.update_word(new_id, "  ", WordType::Word),
            Err(GlosserError::WordEmpty)
        ));
        assert!(
            seq.update_word(new_id, "", WordType::ParaWithIndent)
                .is_ok()
        );
        assert!(matches!(
            seq.update_word(new_id, "x", WordType::PageBreak),
            Err(GlosserError::WordTypeNotAllowed)
        ));

        // deleting restores the original text and page counts
        seq.delete_word(new_id).unwrap();
        assert_eq!(seq.texts[t], orig.texts[t]);
        assert_eq!(pages_of(&seq, t), pages);
        assert!(matches!(
            seq.delete_word(new_id),
            Err(GlosserError::WordNotFound)
        ));

        // a glossed word can't become a non-word type, and an arrowed word can't be deleted
        let arrowed = seq.sequence_description.arrowed_words[0].word_uuid;
        assert!(matches!(
            seq.update_word(arrowed, ",", WordType::Punctuation),
            Err(GlosserError::WordGlossedNonWordType)
        ));
        assert!(matches!(
            seq.delete_word(arrowed),
            Err(GlosserError::WordIsArrowed)
        ));
    }

    //this test requires local files and writes an FODT document of the HQ glosses
    #[test]
    fn make_hq_gloss_document() {
        let gloss_path = "../gkvocab_data/glosses.xml";
        let output_path = "../gkvocab_data/justhq.fodt";
        let page_number = 1;
        let export = ExportFodt {};
        let mut doc = export.document_start("", page_number);

        let mut hq_glosses_vec: Vec<Gloss> = Vec::new();
        let fake_word = Word::default();
        if let Ok(contents) = fs::read_to_string(gloss_path)
            && let Ok(gloss) = Glosses::from_xml(&contents)
        {
            for g in gloss.gloss {
                if g.status == 1 && g.unit > 0 && g.unit < 21 {
                    hq_glosses_vec.push(g.clone());
                }
            }
            for unit in 1..=20 {
                let mut gloss_ocurrances: Vec<GlossOccurrance> = Vec::new();
                for g in &hq_glosses_vec {
                    if g.unit == unit {
                        gloss_ocurrances.push(GlossOccurrance {
                            word: &fake_word,
                            gloss: Some(g),
                            arrowed_state: ArrowedState::Visible,
                            running_count: None,
                            total_count: None,
                        });
                    }
                }
                gloss_ocurrances.sort_by(|a, b| {
                    a.gloss
                        .as_ref()
                        .unwrap()
                        .sort_key
                        .to_lowercase()
                        .cmp(&b.gloss.as_ref().unwrap().sort_key.to_lowercase())
                });
                doc.push_str(
                    format!(
                        r##"
        <text:p text:style-name="P7">Unit {}</text:p>
"##,
                        unit
                    )
                    .as_str(),
                );
                doc.push_str(&export.gloss_table_start());
                doc.push_str(get_gloss_string(&gloss_ocurrances, &export).as_str());
                doc.push_str(
                    r##"
        </table:table>
        <text:p text:style-name="P7"></text:p>
        <text:p text:style-name="P7"></text:p>"##,
                );
            }
            doc.push_str(export.document_end().as_str());
            //allow tables to break between rows
            doc = doc.replace(
                r##"style:may-break-between-rows="false""##,
                r##"style:may-break-between-rows="true""##,
            );
            fs::write(output_path, &doc).unwrap();
        }
    }

    #[test]
    fn save_html_document_from_file() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let gloss_occurrances = seq.as_ref().unwrap().process();
        assert!(gloss_occurrances.is_ok());

        let options = GlossPageOptions {
            filter_unique: false,
            filter_invisible: false,
            sort_key: false,
        };

        let doc = seq.as_ref().unwrap().make_document(
            &gloss_occurrances.unwrap(),
            &ExportHTML {},
            &options,
        );
        let output_path = "../gkvocab_data/ulgv3.html";
        let _ = fs::write(output_path, &doc);
    }

    #[test]
    fn citest_collation_key() {
        let keys = [
            "αστυγειτων, αστυγειτονος, ο",
            "Ελευσις, Ελευσινος, η",
            "ελευθερος",
            "πλην",
            "Ζευς",
            "ω",
            "αβ",
            "α",
        ];
        let mut by_collator: Vec<&str> = keys.to_vec();
        let collator = GREEK_COLLATOR.as_borrowed();
        by_collator.sort_by(|a, b| collator.compare(a, b));
        let mut by_hex: Vec<&str> = keys.to_vec();
        by_hex.sort_by_key(|k| collation_key(k));
        assert_eq!(by_hex, by_collator);
        // a capital doesn't put a key first, as it does by code point
        assert!(collation_key("αστυγειτων") < collation_key("Ελευσις"));
        assert!(collation_key("α").chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn citest_no_blank_pages() {
        let mut seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        assert!(!seq.sequence_description.no_blank_pages);
        // off by default, and then not written, so existing files don't change
        let xml = seq.sequence_description.to_xml().unwrap();
        assert!(!xml.contains("no_blank_pages"));

        seq.sequence_description.no_blank_pages = true;
        let xml = seq.sequence_description.to_xml().unwrap();
        assert!(xml.contains(r#"<sequence_description no_blank_pages="true">"#));
        assert!(SequenceDescription::from_xml(&xml).unwrap().no_blank_pages);

        let options = GlossPageOptions {
            filter_unique: true,
            filter_invisible: true,
            sort_key: true,
        };
        let export = ExportLatex {};
        let blank = export.blank_page();
        let blank_pages = |seq: &Sequence| {
            seq.make_document(&seq.process().unwrap(), &export, &options)
                .matches(&blank)
                .count()
        };
        // only the opening blank page (when start_page is even) remains
        let opening = usize::from(seq.sequence_description.start_page.is_multiple_of(2));
        assert_eq!(blank_pages(&seq), opening);
        seq.sequence_description.no_blank_pages = false;
        assert!(blank_pages(&seq) > opening);
    }

    #[test]
    fn save_latex_document_from_file() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let gloss_occurrances = seq.as_ref().unwrap().process();
        assert!(gloss_occurrances.is_ok());

        let options = GlossPageOptions {
            filter_unique: true,
            filter_invisible: true,
            sort_key: true,
        };

        let doc = seq.as_ref().unwrap().make_document(
            &gloss_occurrances.unwrap(),
            &ExportLatex {},
            &options,
        );
        let output_path = "../gkvocab_data/ulgv3new2.tex";
        let _ = fs::write(output_path, &doc);
    }

    #[test]
    fn save_typst_document_from_file() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let gloss_occurrances = seq.as_ref().unwrap().process();
        assert!(gloss_occurrances.is_ok());

        let options = GlossPageOptions {
            filter_unique: true,
            filter_invisible: true,
            sort_key: true,
        };

        let doc = seq.as_ref().unwrap().make_document(
            &gloss_occurrances.unwrap(),
            &ExportTypst {},
            &options,
        );
        let output_path = "../gkvocab_data/ulgv3.typ";
        let _ = fs::write(output_path, &doc);
    }

    #[test]
    fn save_fodt_document_from_file() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let gloss_occurrances = seq.as_ref().unwrap().process();
        assert!(gloss_occurrances.is_ok());

        let options = GlossPageOptions {
            filter_unique: true,
            filter_invisible: true,
            sort_key: true,
        };

        let doc = seq.as_ref().unwrap().make_document(
            &gloss_occurrances.unwrap(),
            &ExportFodt {},
            &options,
        );
        let output_path = "../gkvocab_data/ulgv3_new.fodt";
        let _ = fs::write(output_path, &doc);
    }

    #[test]
    fn save_page_from_file() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let gloss_occurrances = seq.as_ref().unwrap().process();
        assert!(gloss_occurrances.is_ok());

        let options = GlossPageOptions {
            filter_unique: false,
            filter_invisible: false,
            sort_key: false,
        };

        //let doc = make_document(
        let doc = seq.as_ref().unwrap().make_single_page(
            &gloss_occurrances.unwrap(),
            &ExportHTML {},
            &options,
            24,
        );
        let output_path = "../gkvocab_data/ulgv3_page.html";
        let _ = fs::write(output_path, &doc.unwrap().page);
    }

    #[test]
    fn get_word_counts_per_page() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml");
        assert!(seq.is_ok());

        let gloss_occurrances = seq.as_ref().unwrap().process();
        assert!(gloss_occurrances.is_ok());
        //println!("{:?}", gloss_occurrances.as_ref().unwrap()[3]);
        let words = lines::count_lines(&gloss_occurrances.unwrap()[3]);
        println!("{:?}", words);
    }

    #[cfg(feature = "morpheus")]
    #[test]
    fn local_import_text_morpheus() {
        let input_path =
            "/Users/jeremy/Documents/aaanewsurveyxml/prose/2_Herodotus_1.30.1.4-32.2.2.xml"; //1_Anaxagoras_Fragment_12.xml";
        let output_path = "/Users/jeremy/Documents/aaanewsurveyxml/prose/2_Herodotus_1.30.1.4-32.2.2-processed2.xml"; //1_Anaxagoras_Fragment_12-processsed.xml";
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        let lemmatizer: HashMap<String, GlossUuid> = import::get_morpheus_lemma_table(&seq);

        let source_xml = fs::read_to_string(input_path).unwrap();
        let mut text_struct = import::import_text(&source_xml).unwrap();
        import::lemmatize_text(&mut text_struct, &lemmatizer, Some(morpheus_lemmatize));
        let xml = text_struct.to_xml().unwrap();
        println!("write to: {}", output_path);
        fs::write(output_path, &xml).unwrap();
    }

    #[test]
    fn local_import_text() {
        let input_path =
            "/Users/jeremy/Documents/aaanewsurveyxml/prose/2_Herodotus_1.30.1.4-32.2.2.xml"; //1_Anaxagoras_Fragment_12.xml";
        let output_path = "/Users/jeremy/Documents/aaanewsurveyxml/prose/2_Herodotus_1.30.1.4-32.2.2-processed.xml"; //1_Anaxagoras_Fragment_12-processsed.xml";
        //let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        //let lemmatizer: HashMap<String, GlossUuid> = import::build_lemmatizer(&seq);

        let source_xml = fs::read_to_string(input_path).unwrap();
        let text_struct = import::import_text(&source_xml).unwrap();
        let xml = text_struct.to_xml().unwrap();
        fs::write(output_path, &xml).unwrap();
    }

    #[test]
    fn local_import_dir() {
        //let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();
        //let lemmatizer: HashMap<String, GlossUuid> = import::build_lemmatizer(&seq);

        let input_directory = "/Users/jeremy/Documents/aaanewsurveyxml/poetry";
        let output_directory = format!("{}/output", input_directory);

        let entries = fs::read_dir(input_directory).expect("Failed to read directory");

        for entry in entries {
            let entry = entry.expect("Failed to read directory entry");
            let path = entry.path();

            if path.is_file() && path.extension().is_some_and(|ext| ext == "xml") {
                match fs::read_to_string(&path) {
                    Ok(content) => {
                        let text_struct = import::import_text(&content).unwrap();
                        let xml = text_struct.to_xml().unwrap();

                        if let Some(path_str) = path.to_str()
                            && let Some(file_name) = get_filename_without_extension(path_str)
                        {
                            let output_path =
                                format!("{}/{}-processed.xml", output_directory, file_name);
                            println!("write to: {}", output_path);
                            fs::write(output_path, &xml).unwrap();
                        }
                    }
                    Err(e) => {
                        eprintln!("Error reading file {:?}: {}", path, e);
                    }
                }
            }
        }
    }

    #[cfg(feature = "pdf")]
    #[test]
    fn citest_typst_to_pdf() {
        use exporttypst::ExportTypst;
        // the real template header: imports the vendored packages and uses the IFAO font
        let mut doc = ExportTypst {}.document_start("Test", 1);
        doc.push_str("#fakeitalic(\"λόγος\") #strong[ἄνθρωπος] #sidenote[note] \\u{002A}αἰειγενέτης\n");
        let pdf = typstpdf::typst_to_pdf(&doc).expect("compile");
        assert!(pdf.starts_with(b"%PDF"));
        // the font is embedded
        assert!(pdf.windows(4).any(|w| w == b"IFAO"));

        // errors report the line
        // the pdf zip has the Typst document, the pdf, the fonts and the xml files
        let gloss_uuid = Uuid::new_v4();
        let seq = Sequence {
            sequence_description: SequenceDescription {
                name: String::from("Test Sequence"),
                start_page: 1,
                no_blank_pages: false,
                gloss_names: vec![String::from("gloss1.xml")],
                texts: vec![TextDescription {
                    display: true,
                    text: String::from("text1.xml"),
                    words_per_page: String::from("10"),
                    start: None,
                    end: None,
                }],
                arrowed_words: vec![],
            },
            glosses: vec![Glosses {
                gloss_name: String::from("Gloss 1"),
                gloss: vec![Gloss {
                    uuid: gloss_uuid,
                    lemma: String::from("*λόγος"),
                    def: String::from("word"),
                    ..Default::default()
                }],
            }],
            texts: vec![Text {
                text_name: String::from("Text 1"),
                words: vec![Word {
                    uuid: Uuid::new_v4(),
                    word: String::from("λόγος"),
                    word_type: WordType::Word,
                    ..Default::default()
                }],
                appcrits: None,
                dialect_note: None,
                footnotes: vec![],
            }],
        };
        let data = create_sequence_pdf_zip(&seq, "testsequence.xml").unwrap();
        let mut archive = ZipArchive::new(Cursor::new(data)).unwrap();
        for name in ["doc.typ", "doc.pdf", "IFAOGrec.ttf", "IFAOGrecBold.ttf", "testsequence.xml"] {
            assert!(archive.by_name(name).is_ok(), "{} missing", name);
        }
        let mut pdf = Vec::new();
        archive.by_name("doc.pdf").unwrap().read_to_end(&mut pdf).unwrap();
        assert!(pdf.starts_with(b"%PDF"));

        let err = typstpdf::typst_to_pdf("ok\n#strong[unclosed").unwrap_err();
        assert!(err.starts_with("line 2:"), "{}", err);
        let err = typstpdf::typst_to_pdf("#import \"@preview/notthere:1.0.0\": x").unwrap_err();
        assert!(err.contains("line 1"), "{}", err);
    }

    #[test]
    fn citest_test_zip_roundtrip() {
        let seq_desc = SequenceDescription {
            name: String::from("Test Sequence"),
            start_page: 1,
            no_blank_pages: false,
            gloss_names: vec![String::from("gloss1.xml")],
            texts: vec![TextDescription {
                display: true,
                text: String::from("text1.xml"),
                words_per_page: String::from("10"),
                start: None,
                end: None,
            }],
            arrowed_words: vec![],
        };

        let glosses = vec![Glosses {
            gloss_name: String::from("Gloss 1"),
            gloss: vec![Gloss {
                uuid: Uuid::new_v4(),
                lemma: String::from("lemma"),
                def: String::from("definition"),
                ..Default::default()
            }],
        }];

        let texts = vec![Text {
            text_name: String::from("Text 1"),
            words: vec![Word {
                uuid: Uuid::new_v4(),
                word: String::from("word"),
                word_type: WordType::Word,
                ..Default::default()
            }],
            appcrits: None,
            dialect_note: None,
            footnotes: vec![],
        }];

        let sequence = Sequence {
            sequence_description: seq_desc,
            glosses,
            texts,
        };

        let zip_filename = "sequence.xml";
        let zip_data = create_sequence_zip(&sequence, zip_filename).expect("Failed to create zip");

        // the LaTeX document and the fonts it needs are included
        let mut archive = ZipArchive::new(Cursor::new(zip_data.clone())).unwrap();
        for (name, bytes) in [
            ("IFAOGrec.ttf", IFAOGREC_TTF),
            ("IFAOGrecBold.ttf", IFAOGREC_BOLD_TTF),
        ] {
            let mut f = archive.by_name(name).expect("font missing from zip");
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            assert_eq!(buf, bytes);
        }
        let mut tex = String::new();
        archive.by_name("doc.tex").unwrap().read_to_string(&mut tex).unwrap();
        assert!(tex.contains("BoldFont={IFAOGrecBold.ttf}"));
        assert!(tex.contains("{IFAOGrec.ttf}"));

        // the other formats include their document, the xml files and the fonts
        for format in [ExportFormat::Fodt, ExportFormat::Typst] {
            let data = create_sequence_zip_with_format(&sequence, zip_filename, format).unwrap();
            let mut archive = ZipArchive::new(Cursor::new(data.clone())).unwrap();
            for name in [format.doc_name(), "IFAOGrec.ttf", "IFAOGrecBold.ttf", zip_filename] {
                assert!(archive.by_name(name).is_ok(), "{} missing for {:?}", name, format);
            }
            assert!(archive.by_name("doc.tex").is_err());
            let restored = from_sequence_zip(data, zip_filename).unwrap();
            assert_eq!(restored.texts.len(), sequence.texts.len());
        }
        assert_eq!(ExportFormat::from_name("Typst"), Some(ExportFormat::Typst));
        assert_eq!(ExportFormat::from_name("FODT"), Some(ExportFormat::Fodt));
        assert_eq!(ExportFormat::from_name("latex"), Some(ExportFormat::Latex));
        assert_eq!(ExportFormat::from_name("pdf"), None);

        let restored_sequence =
            from_sequence_zip(zip_data, zip_filename).expect("Failed to read zip");

        assert_eq!(sequence, restored_sequence);
    }

    #[test]
    fn citest_test_get_words_for_gloss() {
        let gloss_uuid = Uuid::new_v4();
        let other_gloss_uuid = Uuid::new_v4();
        let make_word = |word: &str, gloss: Option<Uuid>| Word {
            uuid: Uuid::new_v4(),
            gloss_uuid: gloss,
            word_type: WordType::Word,
            word: String::from(word),
        };

        let make_section = |section: &str| Word {
            uuid: Uuid::new_v4(),
            gloss_uuid: None,
            word_type: WordType::Section,
            word: format!("[section]{}", section),
        };

        let make_line = |line: &str| Word {
            uuid: Uuid::new_v4(),
            gloss_uuid: None,
            word_type: WordType::VerseLine,
            word: format!("[line]{}", line),
        };

        let word_d = make_word("d", Some(gloss_uuid));
        let word_e = make_word("e", Some(other_gloss_uuid));

        let texts = vec![
            Text {
                text_name: String::from("Text 1"),
                words: vec![
                    make_word("a", Some(gloss_uuid)),
                    make_section("1.1"),
                    make_word("b", Some(other_gloss_uuid)),
                    make_word("c", None),
                    make_line("5"),
                    make_section("1.2"),
                    word_d.clone(),
                ],
                appcrits: None,
                dialect_note: None,
                footnotes: vec![],
            },
            Text {
                text_name: String::from("Text 2"),
                words: vec![
                    word_e.clone(),
                    make_section("2.1"),
                    make_line("10"),
                    make_word("f", Some(gloss_uuid)),
                ],
                appcrits: None,
                dialect_note: None,
                footnotes: vec![],
            },
        ];

        let sequence = Sequence {
            sequence_description: SequenceDescription {
                name: String::from("Test Sequence"),
                start_page: 1,
                no_blank_pages: false,
                gloss_names: vec![],
                texts: vec![],
                arrowed_words: vec![
                    GlossArrow {
                        gloss_uuid,
                        word_uuid: word_d.uuid,
                    },
                    GlossArrow {
                        gloss_uuid: other_gloss_uuid,
                        word_uuid: word_e.uuid,
                    },
                ],
            },
            glosses: vec![],
            texts,
        };

        let words = get_words_for_gloss(&sequence, gloss_uuid);
        #[allow(clippy::type_complexity)]
        let found: Vec<(&str, &str, Option<&str>, Option<&str>, bool)> = words
            .iter()
            .map(|w| {
                (
                    w.word.word.as_str(),
                    w.text_name.as_str(),
                    w.section.as_deref(),
                    w.line.as_deref(),
                    w.arrowed,
                )
            })
            .collect();
        assert_eq!(
            found,
            vec![
                ("a", "Text 1", None, None, false),
                // line 5 is followed by section 1.2, so the section is closer
                ("d", "Text 1", Some("1.2"), None, true),
                // line 10 is closer than section 2.1; section 1.2 does not carry over into the next text
                ("f", "Text 2", Some("2.1"), Some("10"), false),
            ]
        );

        assert!(get_words_for_gloss(&sequence, Uuid::new_v4()).is_empty());
    }

    #[test]
    fn citest_test_get_page_for_word() {
        let make_words = |n: usize| -> Vec<Word> {
            (0..n)
                .map(|i| Word {
                    uuid: Uuid::new_v4(),
                    gloss_uuid: None,
                    word_type: WordType::Word,
                    word: format!("w{}", i),
                })
                .collect()
        };
        let make_desc = |display: bool, words_per_page: &str| TextDescription {
            display,
            words_per_page: String::from(words_per_page),
            ..Default::default()
        };

        //text 1: pages of 3, 2, rest; text 2 hidden; text 3: one page
        let texts = vec![
            Text {
                text_name: String::from("Text 1"),
                words: make_words(8),
                appcrits: None,
                dialect_note: None,
                footnotes: vec![],
            },
            Text {
                text_name: String::from("Hidden"),
                words: make_words(4),
                appcrits: None,
                dialect_note: None,
                footnotes: vec![],
            },
            Text {
                text_name: String::from("Text 3"),
                words: make_words(2),
                appcrits: None,
                dialect_note: None,
                footnotes: vec![],
            },
        ];

        let sequence = Sequence {
            sequence_description: SequenceDescription {
                name: String::from("Test Sequence"),
                start_page: 5,
                no_blank_pages: false,
                gloss_names: vec![],
                texts: vec![
                    make_desc(true, "3,2,0"),
                    make_desc(false, "4"),
                    make_desc(true, "2"),
                ],
                arrowed_words: vec![],
            },
            glosses: vec![],
            texts,
        };

        let page = |t: usize, w: usize| sequence.get_page_for_word(sequence.texts[t].words[w].uuid);
        assert_eq!(page(0, 0), Some(5));
        assert_eq!(page(0, 2), Some(5));
        assert_eq!(page(0, 3), Some(6));
        assert_eq!(page(0, 4), Some(6));
        assert_eq!(page(0, 5), Some(7));
        assert_eq!(page(0, 7), Some(7));
        assert_eq!(page(1, 0), None);
        assert_eq!(page(2, 1), Some(8));
        assert_eq!(sequence.get_page_for_word(Uuid::new_v4()), None);
    }

    #[test]
    fn citest_test_update_and_add_gloss() {
        use crate::update::GlossEdit;

        let existing_uuid = Uuid::new_v4();
        let mut sequence = Sequence {
            sequence_description: SequenceDescription::default(),
            glosses: vec![Glosses {
                gloss_name: String::from("testgloss"),
                gloss: vec![Gloss {
                    uuid: existing_uuid,
                    lemma: String::from("old"),
                    unit: 3,
                    status: 1,
                    ..Default::default()
                }],
            }],
            texts: vec![],
        };

        let edit = GlossEdit {
            lemma: "λόγος, λόγου, ὁ",
            sort_key: "λογος, λογου, ο",
            pos: "noun",
            def: "word",
            note: "a note",
        };

        assert!(
            sequence
                .update_gloss(existing_uuid, &edit, "2026-11-10 12:00:00", "user1")
                .is_ok()
        );
        let g = &sequence.glosses[0].gloss[0];
        assert_eq!(g.lemma, "λόγος, λόγου, ὁ");
        assert_eq!(g.sort_key, "λογος, λογου, ο");
        assert_eq!(g.pos, "noun");
        assert_eq!(g.def, "word");
        assert_eq!(g.note, "a note");
        assert_eq!(g.updated, "2026-11-10 12:00:00");
        assert_eq!(g.updated_user, "user1");
        // fields not in the form are kept
        assert_eq!(g.unit, 3);
        assert_eq!(g.status, 1);

        assert_eq!(
            sequence.update_gloss(Uuid::new_v4(), &edit, "", ""),
            Err(GlosserError::UpdateGlossNotFound)
        );

        let new_uuid = sequence
            .add_gloss(&edit, "2026-11-10 12:00:00", "user1")
            .unwrap();
        assert_ne!(new_uuid, existing_uuid);
        assert_eq!(sequence.glosses[0].gloss.len(), 2);
        let g = &sequence.glosses[0].gloss[1];
        assert_eq!(g.uuid, new_uuid);
        assert_eq!(g.lemma, "λόγος, λόγου, ὁ");
        // new glosses must have status > 0 to be valid and appear in the gloss list
        assert_eq!(g.status, 1);
        assert!(sequence.make_glosses_hash().contains_key(&new_uuid));

        let empty_def = GlossEdit { def: " ", ..edit };
        assert_eq!(
            sequence.add_gloss(&empty_def, "", ""),
            Err(GlosserError::GlossMissingField)
        );
        assert_eq!(
            sequence.update_gloss(existing_uuid, &empty_def, "", ""),
            Err(GlosserError::GlossMissingField)
        );

        sequence.glosses.clear();
        assert_eq!(
            sequence.add_gloss(&edit, "", ""),
            Err(GlosserError::AddGlossNoGlossFile)
        );
    }

    #[test]
    fn citest_test_is_safe_file_name() {
        assert!(is_safe_file_name("testsequence.xml"));
        assert!(is_safe_file_name("..hidden.xml"));
        assert!(!is_safe_file_name(""));
        assert!(!is_safe_file_name("."));
        assert!(!is_safe_file_name(".."));
        assert!(!is_safe_file_name("../testsequence.xml"));
        assert!(!is_safe_file_name("dir/testsequence.xml"));
        assert!(!is_safe_file_name("/etc/passwd"));
        assert!(!is_safe_file_name("..\\testsequence.xml"));
    }

    #[test]
    fn save_xml_roundtrip_and_reject_unsafe_names() {
        let seq = Sequence::from_xml("../gkvocab_data/testsequence.xml").unwrap();

        let dir = std::env::temp_dir().join(format!("gkvocab_test_{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let dir_str = dir.to_str().unwrap();

        seq.to_xml(dir_str, "testsequence.xml").unwrap();
        let reloaded = Sequence::from_xml(&format!("{}/testsequence.xml", dir_str)).unwrap();
        assert_eq!(seq, reloaded);
        // the temp files were all renamed into place
        assert!(
            fs::read_dir(&dir).unwrap().all(|f| !f
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp"))
        );

        // an unsafe name anywhere in the sequence is rejected before anything is written
        let empty_dir = dir.join("empty");
        fs::create_dir(&empty_dir).unwrap();
        let empty_dir_str = empty_dir.to_str().unwrap();
        assert!(seq.to_xml(empty_dir_str, "../escape.xml").is_err());
        let mut bad_seq = seq.clone();
        bad_seq.sequence_description.texts[0].text = String::from("../escape.xml");
        assert!(bad_seq.to_xml(empty_dir_str, "testsequence.xml").is_err());
        assert_eq!(fs::read_dir(&empty_dir).unwrap().count(), 0);

        // and refused when reading
        fs::write(
            format!("{}/bad.xml", dir_str),
            bad_seq.sequence_description.to_xml().unwrap(),
        )
        .unwrap();
        assert!(matches!(
            Sequence::from_xml(&format!("{}/bad.xml", dir_str)),
            Err(GlosserError::InvalidInput(_))
        ));

        fs::remove_dir_all(&dir).unwrap();
    }
}
