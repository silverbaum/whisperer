//! Editor for keyterms.txt, with the on/off switch. Edits the file itself, so it stays editable in vim
//! too. Dismissed with `Outcome::Keyterms`.

use std::io;
use std::path::{Path, PathBuf};

use ratatui::layout::{Constraint, Rect};
use ratatui::text::{Line, Text};

use super::guide::state_text;
use super::ui::{
    Binding, Canvas, Form, Input, Reply, Row, Severity, Toast, binding, dim, is_key, modal, percent, row, text,
    text_cell, widget, widget_cell,
};
use super::widgets::{Button, Switch, TextArea};
use super::{Cx, Message, Outcome, Screen};
use crate::keyterms::{count_terms, read_file, write_file};
use crate::util::plural;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Enabled,
    Text,
    External,
    Cancel,
    Save,
}

/// `path` with the home directory as `~`.
fn tilde(path: &Path, home: Option<&str>) -> String {
    let under = home.filter(|h| *h != "/").and_then(|h| path.strip_prefix(h).ok());
    match under.filter(|rest| !rest.as_os_str().is_empty()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// The file's text as the editor holds it (with unix line ends).
fn read(path: &Path) -> io::Result<String> {
    Ok(TextArea::new(&read_file(path)?).text())
}

fn cannot(what: &str, shown: &str, error: &io::Error) -> String {
    format!("could not {what} {shown}: {error}")
}

struct Widgets {
    enabled: Switch,
    text: TextArea,
    external: Button,
    cancel: Button,
    save: Button,
}

impl Widgets {
    /// Without `loaded` there is no text to edit: the file couldn't be read.
    fn rows<'a>(&'a mut self, help: &'a str, loaded: bool) -> Vec<Row<'a, Id>> {
        let on = self.enabled.on;
        self.text.dimmed = !on;
        let state = state_text(
            on,
            "On: sent to the transcription model and to cleanup",
            "Off: not sent anywhere; the list is kept",
        );
        let terms = if loaded {
            let n = count_terms(&self.text.text());
            format!("{n} term{}", plural(n))
        } else {
            String::new()
        };
        let editor = if loaded {
            widget(Id::Text, &mut self.text).fill()
        } else {
            text("The file could not be read, so it is left as it is.").fill()
        };
        let switch = widget_cell(Constraint::Length(7), Id::Enabled, &mut self.enabled);
        let external = widget_cell(Constraint::Length(self.external.width()), Id::External, &mut self.external);
        let cancel = widget_cell(Constraint::Length(self.cancel.width()), Id::Cancel, &mut self.cancel);
        let save = widget_cell(Constraint::Length(self.save.width()), Id::Save, &mut self.save);
        vec![
            text(Text::styled(help, dim())),
            row(vec![switch, text_cell(Constraint::Fill(1), state)]).gap(1),
            editor.gap(1),
            row(vec![text_cell(Constraint::Fill(1), Text::styled(terms, dim())), external, cancel, save]).gap(1),
        ]
    }
}

pub struct KeytermsScreen {
    form: Form<Id>,
    w: Widgets,
    path: PathBuf,
    shown_path: String,
    help: String,
    /// What the file held when this was opened, and what it held when last read or written.
    opened: Option<String>,
    on_disk: Option<String>,
    /// Whether the switch was on when this was opened.
    enabled: bool,
    /// The text area holds the file's content, so it may be written back.
    loaded: bool,
    /// Waiting for the external editor to close.
    editing: bool,
}

impl KeytermsScreen {
    pub fn new(cx: &Cx) -> Self {
        let path = cx.config.paths.keyterms_file();
        let shown_path = tilde(&path, cx.config.env.get("HOME"));
        let opened = read(&path)
            .map_err(|e| {
                let said = cannot("read", &shown_path, &e);
                cx.mailbox.send(Message::Notify(Toast::new(Severity::Error, said, 10.0)));
            })
            .ok();
        let enabled = cx.settings().use_keyterms;
        let help = format!(
            "Project names, people and jargon, one per line. Sent to the transcription \
             model as hints and to cleanup as preferred spellings. Saved in {shown_path}, \
             so you can also edit it in any editor. Some models (Whisper, Parakeet) \
             don't accept key terms; whisperer warns you and retries without them, \
             or switch them off here."
        );
        let w = Widgets {
            enabled: Switch::new(enabled),
            text: TextArea::new(opened.as_deref().unwrap_or_default()),
            external: Button::new("Open in $EDITOR"),
            cancel: Button::new("Cancel"),
            save: Button::primary("Save"),
        };
        KeytermsScreen {
            form: Form::new(Id::Text),
            w,
            path,
            shown_path,
            help,
            loaded: opened.is_some(),
            on_disk: opened.clone(),
            opened,
            enabled,
            editing: false,
        }
    }

    /// Write the text area to the file; false (and a notification) if that failed.
    fn write(&mut self, cx: &mut Cx) -> bool {
        let text = self.w.text.text();
        if let Err(e) = write_file(&self.path, &text) {
            cx.notify(Severity::Error, cannot("save", &self.shown_path, &e), 10.0);
            return false;
        }
        self.on_disk = Some(read(&self.path).unwrap_or(text));
        true
    }

    /// Save, and hand the terminal to the user's editor.
    fn external(&mut self, cx: &mut Cx) {
        if self.loaded && !self.write(cx) {
            return;
        }
        self.editing = true;
        cx.edit(self.path.clone());
    }

    fn cancel(&self, cx: &mut Cx) {
        // Saved through the editor, it has to be read again.
        match read(&self.path) {
            Ok(now) if self.opened.as_ref() != Some(&now) => {
                cx.dismiss(Outcome::Keyterms { file_changed: true, enabled: self.enabled });
            }
            _ => cx.close(),
        }
    }

    fn save(&mut self, cx: &mut Cx) {
        // Compared with the disk, so that undoing here what was saved in the editor is written too.
        let write = self.loaded && self.on_disk.as_deref() != Some(&self.w.text.text());
        if write && !self.write(cx) {
            return;
        }
        let file_changed = write || self.on_disk != self.opened;
        let enabled = self.w.enabled.on;
        if file_changed || enabled != self.enabled {
            cx.dismiss(Outcome::Keyterms { file_changed, enabled });
        } else {
            cx.close();
        }
    }
}

impl Screen for KeytermsScreen {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let inside = modal(c, area, 90, percent(area.height, 85).max(16), Line::from("Key terms"));
        self.form.draw(c, inside, self.w.rows(&self.help, self.loaded));
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        if let Input::Key(key) = input {
            if is_key(key, "esc") {
                return self.cancel(cx);
            }
            if is_key(key, "ctrl+s") {
                return self.save(cx);
            }
        }
        match self.form.input(input, self.w.rows(&self.help, self.loaded)) {
            Some((Id::External, Reply::Activated)) => self.external(cx),
            Some((Id::Cancel, Reply::Activated)) => self.cancel(cx),
            Some((Id::Save, Reply::Activated)) => self.save(cx),
            _ => {}
        }
    }

    fn message(&mut self, message: &Message, cx: &mut Cx) {
        if !matches!(message, Message::Edited) || !std::mem::take(&mut self.editing) {
            return;
        }
        match read(&self.path) {
            Ok(text) => {
                self.w.text.set(&text);
                self.on_disk = Some(text);
                self.loaded = true;
            }
            Err(e) => {
                self.loaded = false;
                cx.notify(Severity::Error, cannot("read", &self.shown_path, &e), 10.0);
            }
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Cancel"), binding("ctrl+s", "Save")]
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::testing::{Rig, Setup};
    use super::*;
    use crate::keyterms::TEMPLATE;

    fn with_file(content: Option<&[u8]>) -> Rig {
        let content = content.map(<[u8]>::to_vec);
        Setup::default().start(|config, settings| {
            if let Some(content) = content {
                fs::create_dir_all(&config.paths.config_dir).unwrap();
                fs::write(config.paths.keyterms_file(), content).unwrap();
                settings.keyterms = config.keyterms().unwrap_or_default();
            }
        })
    }

    fn open(content: Option<&str>) -> Rig {
        let mut rig = with_file(content.map(str::as_bytes));
        rig.press(&["k"]);
        rig.sees("Project names, people and jargon");
        rig
    }

    fn file(rig: &Rig) -> Option<String> {
        fs::read_to_string(rig.config.paths.keyterms_file()).ok()
    }

    fn closed(rig: &mut Rig) {
        rig.sees_not("Project names, people and jargon");
    }

    #[test]
    fn saves_the_file_and_the_terms_are_used() {
        let mut rig = open(None);
        rig.sees("# whisperer key terms");
        rig.sees("0 terms");
        rig.press(&["ctrl+end"]);
        rig.paste("Kvasir\nJyrki Väänänen  # a person\n");
        rig.sees("2 terms");
        rig.press(&["ctrl+s"]);
        closed(&mut rig);
        assert_eq!(file(&rig).unwrap(), format!("{TEMPLATE}Kvasir\nJyrki Väänänen  # a person\n"));
        assert_eq!(rig.settings().keyterms, ["Kvasir", "Jyrki Väänänen"]);
        rig.sees("2 terms: Kvasir, Jyrki Väänänen");
        rig.sees("2 key terms in use");
    }

    #[test]
    fn cancel_and_an_untouched_save_leave_the_file() {
        for content in [None, Some("Hexbloom\r\nKvasir")] {
            let mut rig = open(content);
            rig.press(&["x", "esc"]);
            closed(&mut rig);
            assert_eq!(file(&rig).as_deref(), content);
            rig.press(&["k", "ctrl+s"]);
            closed(&mut rig);
            assert_eq!(file(&rig).as_deref(), content);
            rig.sees_not("in use");
        }
    }

    #[test]
    fn the_switch_alone_is_saved() {
        let mut rig = open(Some("Kvasir\n"));
        rig.click("● on");
        rig.sees("Off: not sent anywhere; the list is kept");
        rig.click("  Save  "); // not "Saved in …"
        assert!(!rig.settings().use_keyterms);
        assert_eq!(rig.saved("use_keyterms").unwrap(), "false");
        rig.sees("off (1 term kept)");
        assert_eq!(file(&rig).unwrap(), "Kvasir\n");
    }

    #[test]
    fn the_external_editor_gets_the_saved_file_and_is_read_again() {
        let mut rig = open(Some("Kvasir\n"));
        rig.press(&["ctrl+end"]);
        rig.type_text("Ää");
        rig.click("Open in $EDITOR");
        let path = rig.app.edit.take().unwrap();
        assert_eq!(path, rig.config.paths.keyterms_file());
        assert_eq!(file(&rig).unwrap(), "Kvasir\nÄä\n");
        fs::write(&path, "Öljy\n").unwrap();
        rig.app.edited(Ok(()));
        rig.sees("Öljy");
        rig.sees("1 term");
        rig.press(&["esc"]);
        closed(&mut rig);
        assert_eq!(rig.settings().keyterms, ["Öljy"]);
    }

    #[test]
    fn undoing_an_external_edit_is_written() {
        let mut rig = open(Some("Kvasir\n"));
        rig.click("Open in $EDITOR");
        fs::write(rig.config.paths.keyterms_file(), "Other\n").unwrap();
        rig.app.edited(Ok(()));
        rig.click("Other");
        rig.press(&["ctrl+z", "ctrl+s"]);
        assert_eq!(file(&rig).unwrap(), "Kvasir\n");
    }

    #[test]
    fn an_unreadable_file_is_never_written_over() {
        let mut rig = with_file(Some(b"Kv\xffasir\n"));
        rig.press(&["k"]);
        rig.sees("could not read");
        rig.sees("The file could not be read, so it is left as it is.");
        rig.sees_not("# whisperer key terms");
        rig.click("Open in $EDITOR");
        rig.app.edited(Ok(()));
        rig.press(&["x", "ctrl+s"]);
        closed(&mut rig);
        assert_eq!(fs::read(rig.config.paths.keyterms_file()).unwrap(), b"Kv\xffasir\n");
        // Fixed in the editor, it can be edited here.
        rig.press(&["k"]);
        fs::write(rig.config.paths.keyterms_file(), "Kvasir\n").unwrap();
        rig.click("Open in $EDITOR");
        rig.app.edited(Ok(()));
        rig.sees("Kvasir");
        rig.press(&["ctrl+s"]);
        assert_eq!(rig.settings().keyterms, ["Kvasir"]);
    }

    #[test]
    fn a_failed_write_is_reported_and_the_screen_stays() {
        let mut rig = open(Some("Kvasir\n"));
        let path = rig.config.paths.keyterms_file();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        rig.press(&["x", "ctrl+s"]);
        rig.sees("could not save");
        rig.sees("xKvasir");
        rig.click("Open in $EDITOR");
        assert!(rig.app.edit.is_none());
    }

    #[test]
    fn the_path_is_shown_from_home() {
        let path = Path::new("/Users/ää/.config/whisperer/keyterms.txt");
        assert_eq!(tilde(path, Some("/Users/ää")), "~/.config/whisperer/keyterms.txt");
        assert_eq!(tilde(path, Some("/Users/ä")), path.display().to_string());
        assert_eq!(tilde(path, Some("/")), path.display().to_string());
        assert_eq!(tilde(path, None), path.display().to_string());
    }

    #[test]
    fn fits_80_by_24_and_survives_any_size() {
        let mut rig = open(Some("漢字漢字\n👨‍👩‍👧\n"));
        rig.size = (80, 24);
        rig.sees("漢字漢字");
        rig.sees("Open in $EDITOR");
        rig.sees("Save");
        for size in [(40, 10), (5, 3), (1, 1)] {
            rig.size = size;
            rig.draw();
            rig.press(&["tab", "down", "pagedown"]);
        }
    }
}
