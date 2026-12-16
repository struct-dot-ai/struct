//! How the monitor crates' log lines name the share of the tables a line is about.
//!
//! Each caller says how its lines name it, in the [`Words`] it hands to what logs: the check's
//! [`crate::signals::Signals::words`], and the evaluator's configuration. The default names none:
//! one installation keeps its tables to itself, so its lines say nothing about a share and list
//! none. A caller whose tables hold many shares fills in the words its lines use; nothing here
//! holds them.
//!
//! A line puts a slot where it names the share ([`Words::field`], [`Words::prose`], …): the
//! caller's word and the share's id where the caller has a word, nothing where it doesn't.

use std::fmt;

/// How a caller's lines name the share of the tables they are about. Every slot is empty by
/// default, and a line then reads as if the slot weren't there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Words {
    /// Before the share's id among a line's fields; it carries its own leading space.
    pub field: &'static str,
    /// Before the share's id where a line's prose says what it is about.
    pub prose: &'static str,
    /// Before the share's id in a parenthesis, after its first part.
    pub aside: &'static str,
    /// Before the share's id where a line says whose a thing is; "the" without it.
    pub whose: &'static str,
    /// The share's own, before a noun in a line's prose.
    pub possessive: &'static str,
    /// Before the list of the shares a process serves; without it, no line lists them.
    pub list: &'static str,
}

impl Words {
    /// The share's id among a line's fields.
    pub fn field<T: fmt::Display>(&self, id: T) -> Named<T> {
        Named::new(self.field, id)
    }

    /// The share's id in a line's prose.
    pub fn prose<T: fmt::Display>(&self, id: T) -> Named<T> {
        Named::new(self.prose, id)
    }

    /// The share's id in a parenthesis, after its first part.
    pub fn aside<T: fmt::Display>(&self, id: T) -> Named<T> {
        Named::new(self.aside, id)
    }

    /// Whose a thing is: the share's, or "the".
    pub fn whose<T: fmt::Display>(&self, id: T) -> Whose<T> {
        Whose {
            word: self.whose,
            id,
        }
    }

    /// The share's own, before a noun.
    pub fn possessive(&self) -> &'static str {
        self.possessive
    }

    /// The shares a process serves.
    pub fn list<T: fmt::Display>(&self, ids: T) -> Named<T> {
        Named::new(self.list, ids)
    }

    /// Whether lines list the shares a process serves.
    pub fn lists_shares(&self) -> bool {
        !self.list.is_empty()
    }
}

/// A slot's word and the share's id, or nothing: see [`Words`].
pub struct Named<T> {
    word: &'static str,
    value: T,
}

impl<T> Named<T> {
    fn new(word: &'static str, value: T) -> Named<T> {
        Named { word, value }
    }
}

impl<T: fmt::Display> fmt::Display for Named<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.word.is_empty() {
            Ok(())
        } else {
            write!(f, "{}{}", self.word, self.value)
        }
    }
}

/// Whose a thing is: see [`Words::whose`].
pub struct Whose<T> {
    word: &'static str,
    id: T,
}

impl<T: fmt::Display> fmt::Display for Whose<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.word.is_empty() {
            f.write_str("the")
        } else {
            write!(f, "{}{}'s", self.word, self.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_names_nothing() {
        let words = Words::default();
        assert_eq!(
            format!(
                "monitor.x{}{}{} monitor_id=m_1 {} catalog{}{}",
                words.field("s_1"),
                words.prose("s_1"),
                words.aside("s_1"),
                words.whose("s_1"),
                words.possessive(),
                words.list("['s_1']"),
            ),
            "monitor.x monitor_id=m_1 the catalog"
        );
        assert!(!words.lists_shares());
    }

    #[test]
    fn each_slot_is_its_word_and_the_id() {
        let words = Words {
            field: " key=",
            prose: " for key ",
            aside: ", key ",
            whose: "key ",
            possessive: " key's",
            list: " keys=",
        };
        assert_eq!(words.field("s_1").to_string(), " key=s_1");
        assert_eq!(words.prose("s_1").to_string(), " for key s_1");
        assert_eq!(words.aside("s_1").to_string(), ", key s_1");
        assert_eq!(words.whose("s_1").to_string(), "key s_1's");
        assert_eq!(words.possessive(), " key's");
        assert_eq!(words.list("['s_1']").to_string(), " keys=['s_1']");
        assert!(words.lists_shares());
    }
}
