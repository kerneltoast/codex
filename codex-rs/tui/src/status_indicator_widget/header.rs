//! Completed reasoning headings use the status row's sampled transition

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusHeader {
    pub(crate) text: String,
    reasoning: bool,
}

impl From<String> for StatusHeader {
    fn from(text: String) -> Self {
        Self {
            text,
            reasoning: false,
        }
    }
}

impl StatusHeader {
    pub(crate) fn reasoning(text: String) -> Self {
        Self {
            text,
            reasoning: true,
        }
    }

    pub(super) fn is_reasoning(&self) -> bool {
        self.reasoning
    }
}
