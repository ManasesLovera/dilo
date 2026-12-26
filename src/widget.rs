//! What the floating logo widget shows: Idle, Listening, Dictating or Working.
//!
//! The words are fixed and follow the primary language, so no recognized speech
//! is ever shown.

use crate::command::Lang;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WidgetStatus {
    #[default]
    Idle,
    Listening,
    Dictating,
    Working,
}

impl WidgetStatus {
    /// Short pill word in `lang`; `None` in Idle, which shows only the logo.
    pub fn word(self, lang: Lang) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Listening => Some(match lang {
                Lang::Es => "Escuchando",
                Lang::En => "Listening",
            }),
            Self::Dictating => Some(match lang {
                Lang::Es => "Dictando",
                Lang::En => "Dictating",
            }),
            Self::Working => Some(match lang {
                Lang::Es => "Trabajando",
                Lang::En => "Working",
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_follow_both_languages_and_idle_has_no_pill() {
        assert_eq!(WidgetStatus::Idle.word(Lang::Es), None);
        assert_eq!(WidgetStatus::Idle.word(Lang::En), None);
        assert_eq!(WidgetStatus::Listening.word(Lang::Es), Some("Escuchando"));
        assert_eq!(WidgetStatus::Listening.word(Lang::En), Some("Listening"));
        assert_eq!(WidgetStatus::Dictating.word(Lang::Es), Some("Dictando"));
        assert_eq!(WidgetStatus::Dictating.word(Lang::En), Some("Dictating"));
        assert_eq!(WidgetStatus::Working.word(Lang::Es), Some("Trabajando"));
        assert_eq!(WidgetStatus::Working.word(Lang::En), Some("Working"));
    }
}
