//! Why something is held or refused, and which notes that names.

use serde::{Serialize, Serializer};
use std::fmt;

/// A text for the person, with the path of every note that it names. `Claims`
/// looks for a desktop claim on these notes and never reads the text. A check
/// that names a note therefore fails with one of these, as the error itself or
/// as its context. Its constructors say which notes there are, also when there
/// are none, so there is no conversion from a plain text.
#[derive(Clone, Debug)]
pub(crate) struct Reason {
    text: String,
    notes: Vec<String>,
}

impl Reason {
    /// A text that names no note.
    pub fn plain(text: impl Into<String>) -> Self {
        Self::naming::<&str>([], text)
    }

    pub fn naming<P: Into<String>>(
        notes: impl IntoIterator<Item = P>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            notes: notes.into_iter().map(Into::into).collect(),
        }
    }

    /// The whole text of an error, with the notes of the check that failed.
    pub fn of(error: &anyhow::Error) -> Self {
        Self::naming(Self::notes_of(error), format!("{error:#}"))
    }

    // Only the outermost one is found, so `around` repeats the inner notes.
    fn notes_of(error: &anyhow::Error) -> Vec<String> {
        (error.downcast_ref::<Self>()).map_or_else(Vec::new, |reason| reason.notes.clone())
    }

    /// This one as the context of an error that can name notes of its own.
    pub fn around(mut self, error: anyhow::Error) -> anyhow::Error {
        self.notes.extend(Self::notes_of(&error));
        error.context(self)
    }

    /// Another text about the same notes.
    pub fn map(self, text: impl FnOnce(&str) -> String) -> Self {
        Self {
            text: text(&self.text),
            ..self
        }
    }

    /// Both texts and the notes of both.
    pub fn and(self, next: &Self) -> Self {
        self.map(|text| format!("{text}. {next}")).also(&next.notes)
    }

    /// The same text about these notes too.
    pub fn also<P: Into<String>>(mut self, notes: impl IntoIterator<Item = P>) -> Self {
        self.notes.extend(notes.into_iter().map(Into::into));
        self
    }

    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

/// A [`Reason`] with the notes that its text names first.
macro_rules! naming {
    ($notes:expr, $($text:tt)+) => {
        $crate::reason::Reason::naming($notes, format!($($text)+))
    };
}
pub(crate) use naming;

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Reason {}

impl Serialize for Reason {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}
