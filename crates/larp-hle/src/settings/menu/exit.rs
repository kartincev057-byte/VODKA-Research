use std::sync::OnceLock;

use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Choice {
    #[default]
    Action,
    Cancel,
    Confirm,
}

impl Choice {
    /// Returns true only for a confirmation edge on the explicitly selected action.
    fn apply(&mut self, act: u32) -> bool {
        *self = match (*self, act) {
            (Self::Action, CONFIRM) => Self::Cancel,
            (Self::Cancel | Self::Confirm, BACK) | (Self::Cancel, CONFIRM) => Self::Action,
            (Self::Cancel, RIGHT | DOWN) => Self::Confirm,
            (Self::Confirm, LEFT | UP) => Self::Cancel,
            (Self::Confirm, CONFIRM) => return true,
            _ => *self,
        };
        false
    }
}

pub(super) fn act_on(s: &mut State, act: u32) {
    if s.menu.exit == Choice::Action {
        if act & (LEFT | PREV_PAGE) != 0 {
            s.menu.page = EXIT_PAGE - 1;
            return;
        }
        if act & (RIGHT | NEXT_PAGE) != 0 {
            s.menu.page = 0;
            return;
        }
        if act & BACK != 0 {
            close(s);
            return;
        }
    }
    if s.menu.exit.apply(act) {
        close_with(s, CONFIRM);
        crate::modules::lifecycle::end_title("menu exit", Box::new(|| {}));
    }
}

pub(super) fn russian() -> bool {
    static RU: OnceLock<bool> = OnceLock::new();
    *RU.get_or_init(|| {
        let mut locale = [0u16; 85];
        crate::modules::kernel::GetUserDefaultLocaleName(locale.as_mut_ptr(), locale.len() as i32);
        locale.starts_with(&[b'r' as u16, b'u' as u16]) && matches!(locale[2], 0 | 45)
    })
}

pub(super) fn show(choice: Choice) {
    let (title, warning, cancel, confirm, hints, tab_hints) = if russian() {
        (
            "ВЫЙТИ ИЗ ИГРЫ",
            "НЕСОХРАНЕННЫЙ ПРОГРЕСС МОЖЕТ БЫТЬ ПОТЕРЯН.",
            "ОТМЕНА",
            "ВЫЙТИ",
            "A/Enter ВЫБРАТЬ   B/Esc ОТМЕНА",
            "A/Enter ВЫБРАТЬ   B/Esc ЗАКРЫТЬ   F10 СКРЫТЬ",
        )
    } else {
        (
            "Exit to desktop",
            "Unsaved progress may be lost.",
            "Cancel",
            "Exit",
            "A/Enter select   B/Esc cancel",
            "A/Enter select   B/Esc close   F10 hide",
        )
    };
    let mut rows = vec![
        title_bar(EXIT_PAGE),
        rule(),
        row(Band::Plain, vec![span(2, title, Tone::Heading)]),
    ];
    if choice != Choice::Action {
        rows.push(row(Band::Plain, vec![span(2, warning, Tone::Later)]));
        rows.push(row(
            Band::Plain,
            vec![
                span(
                    2,
                    format!(
                        "{} {cancel}",
                        if choice == Choice::Cancel { ">" } else { " " }
                    ),
                    Tone::Value,
                ),
                span(
                    22,
                    format!(
                        "{} {confirm}",
                        if choice == Choice::Confirm { ">" } else { " " }
                    ),
                    Tone::Value,
                ),
            ],
        ));
    }
    rows.push(rule());
    rows.push(row(
        Band::Plain,
        vec![span(
            2,
            if choice == Choice::Action {
                tab_hints
            } else {
                hints
            },
            Tone::Dim,
        )],
    ));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_requires_explicit_selection_and_a_fresh_confirm() {
        let mut choice = Choice::default();
        for act in [
            CONFIRM,
            CONFIRM,
            CONFIRM,
            BACK,
            CONFIRM,
            RIGHT | CONFIRM,
            RIGHT,
            BACK,
        ] {
            assert!(!choice.apply(act));
        }
        assert_eq!(choice, Choice::Action);
        assert!(!choice.apply(CONFIRM));
        assert_eq!(choice, Choice::Cancel);
        assert!(!choice.apply(RIGHT));
        assert!(choice.apply(CONFIRM));
    }
}
