use crate::glosses::Gloss;
use crate::texts::{Word, WordType};
use crate::{GlossArrow, GlossUuid, GlosserError, Sequence, WordUuid};
use uuid::Uuid;

//paragraph markers carry no text; every other type needs some
fn check_word(word: &str, word_type: &WordType) -> Result<(), GlosserError> {
    match word_type {
        WordType::PageBreak | WordType::InvalidType => Err(GlosserError::WordTypeNotAllowed),
        WordType::ParaWithIndent | WordType::ParaNoIndent => Ok(()),
        _ if word.trim().is_empty() => Err(GlosserError::WordEmpty),
        _ => Ok(()),
    }
}

//index into a text's words_per_page counts for the page holding word_index, and the number of
//words actually on that page, following the same pagination as make_single_page and get_page_for_word.
//The last page holds the rest of the text, so its words are counted rather than read from its stored count.
fn page_slot(pages: &[usize], text_len: usize, word_index: usize) -> Option<(usize, usize)> {
    let mut index = 0;
    for (i, w) in pages.iter().enumerate() {
        if i == pages.len() - 1 {
            return (word_index >= index).then(|| (i, text_len.saturating_sub(index)));
        }
        if text_len < index + w {
            //make_single_page skips out of range pages without advancing
            continue;
        }
        if word_index >= index && word_index < index + w {
            return Some((i, *w));
        }
        index += w;
    }
    None
}

//the user editable fields of a gloss
pub struct GlossEdit<'a> {
    pub lemma: &'a str,
    pub sort_key: &'a str,
    pub pos: &'a str,
    pub def: &'a str,
    pub note: &'a str,
}

impl GlossEdit<'_> {
    fn check(&self) -> Result<(), GlosserError> {
        if self.lemma.trim().is_empty() || self.pos.trim().is_empty() || self.def.trim().is_empty()
        {
            return Err(GlosserError::GlossMissingField);
        }
        Ok(())
    }
}

impl Sequence {
    //(text index, word index) of a word
    fn find_word(&self, word_uuid: WordUuid) -> Option<(usize, usize)> {
        self.texts.iter().enumerate().find_map(|(t_idx, t)| {
            t.words
                .iter()
                .position(|w| w.uuid == word_uuid)
                .map(|w_idx| (t_idx, w_idx))
        })
    }

    //grow or shrink the page holding word_index by one word, so later page breaks don't shift
    fn adjust_page_count(
        &mut self,
        t_idx: usize,
        word_index: usize,
        add: bool,
    ) -> Result<(), GlosserError> {
        let text_len = self.texts[t_idx].words.len();
        let Some(desc) = self.sequence_description.texts.get_mut(t_idx) else {
            return Ok(());
        };
        let mut pages: Vec<usize> = desc
            .words_per_page
            .split(',')
            .filter_map(|s| s.trim().parse::<usize>().ok())
            .collect();
        if let Some((i, on_page)) = page_slot(&pages, text_len, word_index) {
            if i == pages.len() - 1 {
                //the last page isn't used for pagination (it holds the rest of the text), but keep
                //its count in step with the words on it so the counts add up to the text's length
                pages[i] = if add { on_page + 1 } else { on_page.saturating_sub(1) };
            } else if add {
                pages[i] += 1;
            } else if pages[i] <= 1 {
                return Err(GlosserError::WordLastOnPage);
            } else {
                pages[i] -= 1;
            }
            desc.words_per_page = pages
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
        }
        Ok(())
    }

    //insert a new word before or after an existing word, on the same page as that word
    pub fn insert_word(
        &mut self,
        target_uuid: WordUuid,
        after: bool,
        word: &str,
        word_type: WordType,
    ) -> Result<WordUuid, GlosserError> {
        check_word(word, &word_type)?;
        let (t_idx, w_idx) = self
            .find_word(target_uuid)
            .ok_or(GlosserError::WordNotFound)?;
        self.adjust_page_count(t_idx, w_idx, true)?;
        let uuid = Uuid::new_v4();
        let pos = if after { w_idx + 1 } else { w_idx };
        self.texts[t_idx].words.insert(
            pos,
            Word {
                uuid,
                gloss_uuid: None,
                word_type,
                word: word.trim().to_string(),
            },
        );
        Ok(uuid)
    }

    pub fn update_word(
        &mut self,
        word_uuid: WordUuid,
        word: &str,
        word_type: WordType,
    ) -> Result<(), GlosserError> {
        check_word(word, &word_type)?;
        let (t_idx, w_idx) = self
            .find_word(word_uuid)
            .ok_or(GlosserError::WordNotFound)?;
        let w = &mut self.texts[t_idx].words[w_idx];
        //only WordType::Word may be glossed (and so arrowed)
        if word_type != WordType::Word && w.gloss_uuid.is_some() {
            return Err(GlosserError::WordGlossedNonWordType);
        }
        w.word = word.trim().to_string();
        w.word_type = word_type;
        Ok(())
    }

    pub fn delete_word(&mut self, word_uuid: WordUuid) -> Result<(), GlosserError> {
        let (t_idx, w_idx) = self
            .find_word(word_uuid)
            .ok_or(GlosserError::WordNotFound)?;
        if self
            .sequence_description
            .arrowed_words
            .iter()
            .any(|a| a.word_uuid == word_uuid)
        {
            return Err(GlosserError::WordIsArrowed);
        }
        if self.texts[t_idx]
            .appcrits
            .as_ref()
            .is_some_and(|a| a.iter().any(|ap| ap.word_uuid == word_uuid))
        {
            return Err(GlosserError::WordHasAppCrit);
        }
        if self
            .sequence_description
            .texts
            .iter()
            .any(|d| d.start == Some(word_uuid) || d.end == Some(word_uuid))
        {
            return Err(GlosserError::WordIsTextBoundary);
        }
        self.adjust_page_count(t_idx, w_idx, false)?;
        self.texts[t_idx].words.remove(w_idx);
        Ok(())
    }

    pub fn update_gloss(
        &mut self,
        gloss_uuid: GlossUuid,
        edit: &GlossEdit,
        updated: &str,
        updated_user: &str,
    ) -> Result<(), GlosserError> {
        edit.check()?;
        for glosses in &mut self.glosses {
            for gloss in &mut glosses.gloss {
                if gloss.uuid == gloss_uuid {
                    gloss.lemma = edit.lemma.to_string();
                    gloss.sort_key = edit.sort_key.to_string();
                    gloss.pos = edit.pos.to_string();
                    gloss.def = edit.def.to_string();
                    gloss.note = edit.note.to_string();
                    gloss.updated = updated.to_string();
                    gloss.updated_user = updated_user.to_string();
                    return Ok(());
                }
            }
        }
        Err(GlosserError::UpdateGlossNotFound)
    }

    //new glosses are added to the sequence's first gloss file
    pub fn add_gloss(
        &mut self,
        edit: &GlossEdit,
        updated: &str,
        updated_user: &str,
    ) -> Result<GlossUuid, GlosserError> {
        edit.check()?;
        let Some(glosses) = self.glosses.first_mut() else {
            return Err(GlosserError::AddGlossNoGlossFile);
        };
        let uuid = Uuid::new_v4();
        glosses.gloss.push(Gloss {
            uuid,
            parent_id: None,
            lemma: edit.lemma.to_string(),
            sort_key: edit.sort_key.to_string(),
            morpheus_key: None,
            def: edit.def.to_string(),
            pos: edit.pos.to_string(),
            unit: 0,
            note: edit.note.to_string(),
            updated: updated.to_string(),
            status: 1,
            updated_user: updated_user.to_string(),
        });
        Ok(uuid)
    }

    pub fn set_gloss(
        &mut self,
        word_uuid: WordUuid,
        gloss_uuid: Option<GlossUuid>,
    ) -> Result<(), GlosserError> {
        let mut found = false;
        //the word must not be arrowed when changing its gloss
        for a in &self.sequence_description.arrowed_words {
            if a.word_uuid == word_uuid {
                return Err(GlosserError::SetGlossWordIsArrowed);
            }
        }

        'outer: for text in &mut self.texts {
            for word in &mut text.words {
                if word.uuid == word_uuid {
                    word.gloss_uuid = gloss_uuid;
                    found = true;
                    break 'outer;
                }
            }
        }
        if found {
            Ok(())
        } else {
            Err(GlosserError::SetGlossWordNotFound)
        }
    }

    pub fn arrow_word(
        &mut self,
        word_uuid: WordUuid,
        gloss_uuid: GlossUuid,
        add: bool,
    ) -> Result<(), GlosserError> {
        //check that word_uuid is actually set to gloss_uuid in the text
        'outer: for text in &mut self.texts {
            for word in &mut text.words {
                if word.uuid == word_uuid {
                    if word.gloss_uuid != Some(gloss_uuid) {
                        return Err(GlosserError::ArrowWordWrongGloss);
                    } else {
                        break 'outer;
                    }
                }
            }
        }
        let mut found = false;
        if !add {
            //if add is false, we can always remove an arrow.
            //only unarrows if word_uuid AND gloss_uuid match
            let orig_len = self.sequence_description.arrowed_words.len();
            self.sequence_description
                .arrowed_words
                .retain(|a| !(a.word_uuid == word_uuid && a.gloss_uuid == gloss_uuid));
            if self.sequence_description.arrowed_words.len() == orig_len - 1 {
                found = true;
            }
        } else {
            //if add is true:
            //we have to be sure this word_uuid isn't already arrowed
            //AND we have to be sure this gloss isn't already arrowed on another word_uuid,
            for a in &self.sequence_description.arrowed_words {
                if a.word_uuid == word_uuid {
                    return Err(GlosserError::ArrowWordWordAlreadyArrowed);
                } else if a.gloss_uuid == gloss_uuid {
                    return Err(GlosserError::ArrowWordGlossAlreadyArrowed);
                }
            }
            self.sequence_description.arrowed_words.push(GlossArrow {
                gloss_uuid,
                word_uuid,
            });
            found = true;
        }
        if found {
            Ok(())
        } else {
            Err(GlosserError::ArrowWordNotFound)
        }
    }
}
