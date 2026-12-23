//! One question on the whole terminal, for commands outside the chat.

use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

use crate::{
    TuiError,
    app::approval_dialog_key_is_armed,
    choice_dialog::{ChoiceAction, ChoiceDialog},
    dialog_frame::{MIN_LAYOUT_HEIGHT, MIN_LAYOUT_WIDTH},
    setup::TerminalGuard,
    style,
};

/// The question and its options. The first option is preselected, so it must be
/// the harmless one.
#[derive(Clone, Debug)]
pub struct TerminalChoice {
    pub title: String,
    pub question: Option<String>,
    pub details: Vec<String>,
    pub options: Vec<String>,
    /// Explains the keys at the foot.
    pub hint: String,
}

/// The index of the chosen option, or `None` when the question was left.
///
/// Nothing typed ahead chooses: characters and pasted text never do, and other
/// keys count only after the question was readable for a moment. An early key
/// starts that time again.
///
/// # Errors
/// The terminal could not be used.
pub fn ask_in_terminal(choice: &TerminalChoice) -> Result<Option<usize>, TuiError> {
    let mut dialog = ChoiceDialog::new(
        choice.title.clone(),
        choice.question.clone(),
        choice.options.clone(),
    )
    .with_details(choice.details.clone())
    .with_footer_hint(choice.hint.clone());
    let theme = style::detect_theme();
    let mut terminal = TerminalGuard::enter()?;
    let mut shown: Option<Instant> = None;
    loop {
        let mut readable = false;
        terminal
            .terminal()
            .draw(|frame| {
                let area = frame.area();
                readable = area.width >= MIN_LAYOUT_WIDTH && area.height >= MIN_LAYOUT_HEIGHT;
                dialog.render(area, frame.buffer_mut(), theme);
            })
            .map_err(TuiError::from)?;
        shown = readable.then(|| shown.unwrap_or_else(Instant::now));
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let interrupt = key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c' | 'd'));
                if interrupt || key.code == KeyCode::Esc {
                    return Ok(None);
                }
                let Some(since) = shown else { continue };
                // Digits would choose an option directly.
                if matches!(key.code, KeyCode::Char(_))
                    || !approval_dialog_key_is_armed(key, since.elapsed())
                {
                    shown = Some(Instant::now());
                    continue;
                }
                match dialog.handle_key(key) {
                    ChoiceAction::Stay => {}
                    ChoiceAction::Cancel => return Ok(None),
                    ChoiceAction::Chosen(index) => return Ok(Some(index)),
                }
            }
            Event::Resize(..) => shown = None,
            Event::Mouse(mouse) => {
                dialog.scroll_wheel(mouse.kind);
            }
            _ => {}
        }
    }
}
