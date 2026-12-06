//! `@font-face` load outcomes.
//!
//! Blitz advances each `@font-face` rule's `src` list itself: a source whose
//! bytes yield no face moves the list to the next source, and a list that
//! runs out is an error (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
//! Page script only learns the outcome through the `FontFace` status and the
//! `FontFaceSet` events, which are the embedder's to fire, so this module
//! records every terminal transition and the embedder drains it
//! (<https://drafts.csswg.org/css-font-loading/#dom-fontface-status>).

use style::font_face::FontFaceRule;
use style::servo_arc::Arc as ServoArc;
use style::shared_lock::Locked;

// https://drafts.csswg.org/css-font-loading/#font-face-css-connection
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontFaceId(pub u64);

pub(crate) struct FontFaceRuleRecord {
    pub rule: ServoArc<Locked<FontFaceRule>>,
    pub sheet: u64,
}

/// One settled `@font-face` rule, named by the identity its CSS connection
/// keeps across CSSOM mutations.
#[derive(Debug, Clone)]
pub struct PendingFontFaceEvent {
    pub id: FontFaceId,
    pub status: FontFaceLoadStatus,
    pub url: Option<String>,
}

/// The terminal state of one rule's source list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFaceLoadStatus {
    /// At least one face registered from one of the rule's sources.
    Loaded,
    /// Every source failed: the rule names no usable font
    /// (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
    Error,
}

/// The current load state of a CSS-connected `@font-face` rule
/// (<https://drafts.csswg.org/css-font-loading/#enumdef-fontfaceloadstatus>).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontFaceRuleStatus {
    Unloaded,
    Loading,
    Loaded,
    Error,
}

impl crate::document::BaseDocument {
    /// Take the `@font-face` rules whose source list settled and empty the
    /// list. A rule is reported once, at the transition that settled it
    /// (<https://drafts.csswg.org/css-font-loading/#dom-fontface-status>).
    pub fn take_pending_font_face_events(&mut self) -> Vec<PendingFontFaceEvent> {
        std::mem::take(&mut self.pending_font_face_events)
    }

    /// Return the current load status of the CSS-connected rule `id`
    /// (<https://drafts.csswg.org/css-font-loading/#dom-fontface-status>).
    pub fn font_face_status(&self, id: FontFaceId) -> FontFaceRuleStatus {
        self.font_face_states
            .get(&id)
            .copied()
            .unwrap_or(FontFaceRuleStatus::Unloaded)
    }

    pub(crate) fn font_face_id(
        &mut self,
        rule: &ServoArc<Locked<FontFaceRule>>,
        sheet: u64,
    ) -> FontFaceId {
        if let Some((id, _)) = self
            .font_face_rules
            .iter()
            .find(|(_, existing)| ServoArc::ptr_eq(&existing.rule, rule))
        {
            return *id;
        }
        let id = FontFaceId(self.next_font_face_id);
        self.next_font_face_id = self.next_font_face_id.saturating_add(1);
        self.font_face_rules.insert(
            id,
            FontFaceRuleRecord {
                rule: rule.clone(),
                sheet,
            },
        );
        id
    }

    pub(crate) fn forget_sheet_font_faces(&mut self, sheet: u64) {
        let ids: Vec<FontFaceId> = self
            .font_face_rules
            .iter()
            .filter(|(_, record)| record.sheet == sheet)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.font_face_rules.remove(id);
            self.font_face_states.remove(id);
        }
        self.font_faces.retain(|face| !ids.contains(&face.key.id));
        self.pending_font_face_events
            .retain(|event| !ids.contains(&event.id));
    }

    pub(crate) fn set_font_face_loading(&mut self, id: FontFaceId) {
        self.font_face_states
            .insert(id, FontFaceRuleStatus::Loading);
    }

    pub(crate) fn record_font_face_settled(
        &mut self,
        id: FontFaceId,
        status: FontFaceLoadStatus,
        url: Option<String>,
    ) {
        let rule_status = match status {
            FontFaceLoadStatus::Loaded => FontFaceRuleStatus::Loaded,
            FontFaceLoadStatus::Error => FontFaceRuleStatus::Error,
        };
        // A rule whose source list settled as an error is no longer a face of
        // its family, so later matching must not select it
        // (<https://drafts.csswg.org/css-fonts-4/#font-face-rule-processing>).
        if status == FontFaceLoadStatus::Error {
            if let Some(face) = self.font_faces.iter_mut().find(|face| face.key.id == id) {
                face.failed = true;
            }
        }
        self.font_face_states.insert(id, rule_status);
        self.pending_font_face_events
            .push(PendingFontFaceEvent { id, status, url });
    }
}
