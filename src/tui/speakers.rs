//! Name a meeting's speakers: one card per voice with things it said. Dismissed with
//! `Outcome::Speakers`.

use std::collections::{BTreeMap, HashMap};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Text};

use super::ui::{
    Binding, Canvas, Form, Input, Reply, Row, Severity, Widget, binding, bold, dim, draw_wrapped, is_key, modal,
    percent, row, styled, text, widget_cell, wrapped_height,
};
use super::widgets::{Button, Switch, TextInput};
use super::{Cx, Outcome, Screen};
use crate::meeting::speakers::stamp;
use crate::meeting::store::{self, Meeting};
use crate::meeting::{Side, labels, query};

const SAMPLE_CHARS: usize = 180;
const SAMPLES: usize = 3;
const HELP: &str =
    "Type a name under each voice, or tick Me. The same name twice means the same person; empty keeps the number.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Name(usize),
    Me(usize),
    Save,
    Summarize,
    Cancel,
}

/// The cards and the buttons are two forms, so that the buttons stay put while the cards scroll.
/// Each form shows one of its widgets as focused; `quiet` keeps the other form's from looking so.
struct Quiet<W> {
    w: W,
    quiet: bool,
}

impl<W> Quiet<W> {
    fn new(w: W) -> Self {
        Quiet { w, quiet: false }
    }
}

impl<W: Widget> Widget for Quiet<W> {
    fn draw(&mut self, c: &mut Canvas, area: Rect, focused: bool) {
        self.w.draw(c, area, focused && !self.quiet);
    }
    fn input(&mut self, input: &Input) -> Reply {
        self.w.input(input)
    }
    fn focusable(&self) -> bool {
        self.w.focusable()
    }
    fn hit(&self, at: Position) -> bool {
        self.w.hit(at)
    }
}

struct Card {
    label: String,
    about: Text<'static>,
    name: Quiet<TextInput>,
    me: Quiet<Switch>,
}

/// Who the voice is, for how long it spoke, and what it said.
fn about(v: &labels::Voice) -> Text<'static> {
    let s = v.seconds as u64;
    let side = match v.sides.first() {
        Some(Side::Mic) if v.sides.len() == 1 => " · on your microphone",
        Some(Side::Call) if v.sides.len() == 1 => " · on the call",
        _ => "",
    };
    let spoke = format!("  spoke {}:{:02}{side}", s / 60, s % 60);
    let mut lines = vec![Line::from(vec![styled(v.label.clone(), bold().fg(Color::Cyan)), styled(spoke, dim())])];
    for (at, said) in &v.samples {
        let said = if said.chars().count() <= SAMPLE_CHARS {
            said.clone()
        } else {
            let head: String = said.chars().take(SAMPLE_CHARS - 1).collect();
            format!("{}…", head.trim_end())
        };
        lines.push(Line::from(vec![styled(format!(" {} ", stamp(*at)), dim()), styled(said, Style::new())]));
    }
    Text::from(lines)
}

fn card_rows(cards: &mut [Card]) -> Vec<Row<'_, Id>> {
    let mut rows = Vec::new();
    for (i, card) in cards.iter_mut().enumerate() {
        rows.push(text(card.about.clone()).gap(u16::from(i > 0)));
        rows.push(row(vec![
            widget_cell(Constraint::Fill(1), Id::Name(i), &mut card.name),
            // " ● on   Me"
            widget_cell(Constraint::Length(10), Id::Me(i), &mut card.me),
        ]));
    }
    rows
}

fn button_rows(buttons: &mut [Quiet<Button>; 3]) -> Vec<Row<'_, Id>> {
    let cells = buttons.iter_mut().zip([Id::Save, Id::Summarize, Id::Cancel]);
    vec![row(cells.map(|(b, id)| widget_cell(Constraint::Length(b.w.width()), id, b)).collect())]
}

pub struct SpeakersScreen {
    meeting: Meeting,
    title: String,
    cards: Vec<Card>,
    buttons: [Quiet<Button>; 3],
    focus: Id,
    card_form: Form<Id>,
    button_form: Form<Id>,
}

impl SpeakersScreen {
    pub fn new(meeting: Meeting) -> Self {
        let cards: Vec<Card> = labels::voices(&meeting, SAMPLES)
            .into_iter()
            .map(|v| {
                let me = meeting.you.as_ref().is_some_and(|you| you.contains(&v.label));
                let given = meeting.names.get(&v.label).map_or("", String::as_str);
                let mut name = TextInput::new(given, &format!("name of {}", v.label));
                (name.max_len, name.disabled) = (labels::MAX_NAME, me);
                let mut switch = Switch::new(me);
                switch.label = "Me".into();
                Card { about: about(&v), label: v.label, name: Quiet::new(name), me: Quiet::new(switch) }
            })
            .collect();
        let name = Some(query::display_name(&meeting)).filter(|n| !n.is_empty()).unwrap_or_else(|| meeting.id.clone());
        let buttons =
            [Button::primary("Save"), Button::new("Save + rewrite summary"), Button::new("Cancel")].map(Quiet::new);
        let mut screen = SpeakersScreen {
            meeting,
            title: format!("Who is who? · {name}"),
            cards,
            buttons,
            focus: Id::Save,
            card_form: Form::new(Id::Name(0)),
            button_form: Form::new(Id::Save),
        };
        screen.focus_on(screen.order()[0]);
        screen
    }

    /// What can have the focus, in order.
    fn order(&self) -> Vec<Id> {
        let cards = self.cards.iter().enumerate().flat_map(|(i, card)| {
            let name = (!card.name.w.disabled).then_some(Id::Name(i));
            name.into_iter().chain([Id::Me(i)])
        });
        cards.chain([Id::Save, Id::Summarize, Id::Cancel]).collect()
    }

    fn on_buttons(&self) -> bool {
        matches!(self.focus, Id::Save | Id::Summarize | Id::Cancel)
    }

    fn focus_on(&mut self, id: Id) {
        self.focus = id;
        let on_buttons = self.on_buttons();
        let form = if on_buttons { &mut self.button_form } else { &mut self.card_form };
        form.focus = Some(id);
        form.reveal();
    }

    /// Move the focus, around the ends (Tab) or stopping at them (arrows).
    fn step(&mut self, by: isize, around: bool) {
        let order = self.order();
        let at = order.iter().position(|id| *id == self.focus).unwrap_or(0) as isize + by;
        let len = order.len() as isize;
        let at = if around { at.rem_euclid(len) } else { at.clamp(0, len - 1) };
        self.focus_on(order[at as usize]);
    }

    fn save(&mut self, summarize: bool, cx: &mut Cx) {
        let me: Vec<String> = self.cards.iter().filter(|c| c.me.w.on).map(|c| c.label.clone()).collect();
        let names: BTreeMap<String, String> =
            self.cards.iter().filter(|c| !c.me.w.on).map(|c| (c.label.clone(), c.name.w.value.clone())).collect();
        let failed = |e: String, cx: &mut Cx| cx.notify(Severity::Error, format!("Names not saved: {e}"), 5.0);
        let _held = match store::acquire(&self.meeting) {
            Ok(Some(held)) => held,
            Ok(None) => {
                let busy = "This meeting is still being processed; try again when it is done";
                return cx.notify(Severity::Warning, busy, 5.0);
            }
            Err(e) => return failed(e.to_string(), cx),
        };
        let mut meeting = match store::load_meta(&self.meeting.path) {
            Ok(meeting) => meeting,
            Err(e) => return failed(e.to_string(), cx),
        };
        let pairs = |m: &Meeting| m.speakers.iter().cloned().collect::<HashMap<_, _>>();
        if pairs(&meeting) != pairs(&self.meeting) {
            return failed("the speakers were matched again meanwhile; open the meeting again".into(), cx);
        }
        // None (not known) stays None: ticking nobody isn't the same as saying it was nobody.
        let you = (!me.is_empty() || meeting.you.is_some()).then_some(me);
        match labels::assign(&mut meeting, you, &names) {
            Ok(true) => {}
            Ok(false) => {
                let edited = format!(
                    "transcript.md has been edited, so its labels stay; `whisperer meetings clean {}` writes it again",
                    meeting.id
                );
                cx.notify(Severity::Warning, edited, 10.0);
            }
            Err(e) => return failed(e.to_string(), cx),
        }
        cx.dismiss(Outcome::Speakers { meeting: Box::new(meeting), summarize });
    }

    /// What the focused or clicked widget replied.
    fn replied(&mut self, id: Id, reply: Reply, cx: &mut Cx) {
        match (id, reply) {
            (Id::Name(i), Reply::Activated) => {
                let next = (i + 1..self.cards.len()).find(|&n| !self.cards[n].name.w.disabled);
                self.focus_on(next.map_or(Id::Save, Id::Name));
            }
            (Id::Me(i), Reply::Changed) => {
                let card = &mut self.cards[i];
                card.name.w.disabled = card.me.w.on;
            }
            (Id::Save, Reply::Activated) => self.save(false, cx),
            (Id::Summarize, Reply::Activated) => self.save(true, cx),
            (Id::Cancel, Reply::Activated) => cx.close(),
            _ => {}
        }
    }
}

impl Screen for SpeakersScreen {
    fn draw(&mut self, c: &mut Canvas, area: Rect, _cx: &Cx) {
        let width = percent(area.width, 90).min(110);
        let inside = modal(c, area, width, percent(area.height, 90), Line::from(self.title.as_str()));
        let help = Text::from(styled(HELP, dim()));
        let [top, cards, _, buttons] = Layout::vertical([
            Constraint::Length(wrapped_height(&help, inside.width)),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inside);
        draw_wrapped(c, top, &help);
        let on_buttons = self.on_buttons();
        for card in &mut self.cards {
            (card.name.quiet, card.me.quiet) = (on_buttons, on_buttons);
        }
        for button in &mut self.buttons {
            button.quiet = !on_buttons;
        }
        // A line between the help and the first card, when there is room.
        let gap = u16::from(cards.height > 6);
        let cards = Rect { y: cards.y + gap, height: cards.height - gap, ..cards };
        self.card_form.draw(c, cards, card_rows(&mut self.cards));
        self.button_form.draw(c, buttons, button_rows(&mut self.buttons));
    }

    fn input(&mut self, input: &Input, cx: &mut Cx) {
        let replied = match input {
            Input::Key(key) => {
                let shift_tab = key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT);
                if is_key(key, "esc") {
                    return cx.close();
                } else if is_key(key, "ctrl+s") {
                    return self.save(false, cx);
                } else if is_key(key, "backtab") || shift_tab {
                    return self.step(-1, true);
                } else if is_key(key, "tab") {
                    return self.step(1, true);
                } else if is_key(key, "up") {
                    return self.step(-1, false);
                } else if is_key(key, "down") {
                    return self.step(1, false);
                } else if is_key(key, "pageup") || is_key(key, "pagedown") || !self.on_buttons() {
                    self.card_form.input(input, card_rows(&mut self.cards))
                } else {
                    self.button_form.input(input, button_rows(&mut self.buttons))
                }
            }
            Input::Paste(_) if self.on_buttons() => None,
            Input::Paste(_) => self.card_form.input(input, card_rows(&mut self.cards)),
            Input::Mouse(mouse) => {
                let replied = self
                    .card_form
                    .input(input, card_rows(&mut self.cards))
                    .or_else(|| self.button_form.input(input, button_rows(&mut self.buttons)));
                // As the form does: only the left button moves the focus, and nothing scrolls then.
                if let (MouseEventKind::Down(MouseButton::Left), Some((id, _))) = (mouse.kind, replied) {
                    self.focus = id;
                }
                replied
            }
        };
        if let Some((id, reply)) = replied {
            self.replied(id, reply, cx);
        }
    }

    fn bindings(&self, _cx: &Cx) -> Vec<Binding> {
        vec![binding("esc", "Cancel"), binding("ctrl+s", "Save")]
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::meetings::tests::meeting;
    use super::super::testing::{Rig, Setup};
    use super::*;
    use crate::config::Config;
    use crate::meeting::store::{ChunkMeta, ChunkStatus};
    use crate::openrouter::Segment;
    use crate::util::lock;

    const TRANSCRIPT: &str = "# Meeting transcript\n\n**Speaker 1** (00:00) Shall we start with the budget?\n\
                              **Speaker 2** (00:05) Yes, the rent went up again.\n";

    fn segment(start: f64, end: f64, speaker: i64, text: &str) -> Segment {
        Segment { start, end, speaker, text: text.into() }
    }

    fn talk(config: &Config, segments: Vec<Segment>) -> Meeting {
        let mut m = meeting(config, "Budget", 0, Some("We agreed."));
        let speakers = segments.len() as i64;
        m.speakers = (0..speakers).map(|i| (format!("c1:{i}"), format!("Speaker {}", i + 1))).collect();
        m.chunks = vec![ChunkMeta {
            index: 1,
            offset_s: 0.0,
            duration_s: 60.0,
            status: ChunkStatus::Done,
            error: None,
            segments,
            sides: (0..speakers).map(|i| (i, Side::Mic)).collect(),
        }];
        fs::write(m.transcript_path(), TRANSCRIPT).unwrap();
        store::save_meta(&m).unwrap();
        m
    }

    fn two() -> Vec<Segment> {
        vec![
            segment(0.0, 4.0, 0, "um shall we start with the budget"),
            segment(5.0, 25.0, 1, "yes the rent went up again"),
        ]
    }

    /// The speakers screen of a meeting with these things said.
    fn open(segments: Vec<Segment>) -> (Rig, Meeting) {
        let mut made = None;
        let mut r = Setup::default().start(|config, _| made = Some(talk(config, segments)));
        r.press(&["h", "enter", "s"]);
        r.sees("Who is who? · Budget");
        (r, made.unwrap())
    }

    fn saved(m: &Meeting) -> Meeting {
        store::load_meta(&m.path).unwrap()
    }

    fn names(m: &Meeting) -> Vec<(String, String)> {
        saved(m).names.into_iter().collect()
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn speakers_are_named_from_the_details() {
        let (mut r, m) = open(two());
        r.sees("Speaker 2  spoke 0:20 · on your microphone");
        r.sees(" 00:05 yes the rent went up again");
        r.sees("name of Speaker 1");
        r.type_text("Anna");
        r.press(&["enter"]);
        r.type_text("Ben *B*");
        r.press(&["ctrl+s"]);
        r.sees("speakers: Anna, Ben B");
        r.sees("Speaker names saved in the transcript");
        let text = fs::read_to_string(m.transcript_path()).unwrap();
        // The cleaned text stays.
        assert!(text.contains("**Anna** (00:00) Shall we start"), "{text}");
        assert!(text.contains("**Ben B** (00:05) Yes, the rent"), "{text}");
        assert_eq!(names(&m), [pair("Speaker 1", "Anna"), pair("Speaker 2", "Ben B")]);
        assert_eq!(saved(&m).you, None);
    }

    #[test]
    fn ticking_me_and_rewriting_the_summary() {
        let (mut r, m) = open(two());
        r.press(&["tab", "tab", "tab", "space"]);
        r.sees("● on   Me");
        // The field it disabled takes nothing, and Tab passes it by.
        r.press(&["backtab"]);
        r.type_text("x");
        assert_eq!(saved(&m).you, None);
        r.click("Save + rewrite summary");
        r.wait_for("the summary is rewritten");
        assert_eq!(*lock(&r.system.summarized), std::slice::from_ref(&m.id));
        assert_eq!(saved(&m).you, Some(vec!["Speaker 2".to_string()]));
        assert_eq!(names(&m), []);
        assert!(fs::read_to_string(m.transcript_path()).unwrap().contains("**You** (00:05)"));
        r.sees_not("Who is who?");

        // Opened again: ticked, and unticking it says it was nobody.
        r.press(&["s"]);
        r.sees("● on   Me");
        r.click("● on   Me");
        r.sees_not("● on");
        r.press(&["ctrl+s"]);
        assert_eq!(saved(&m).you, Some(vec![]));
    }

    #[test]
    fn enter_goes_through_the_enabled_names_to_save() {
        let mut segments = two();
        segments.push(segment(30.0, 31.0, 2, "ok"));
        let (mut r, m) = open(segments);
        r.press(&["tab", "tab", "tab", "space", "tab"]); // me: the second
        r.press(&["up", "up", "up"]);
        r.type_text("Åsa");
        r.press(&["enter"]);
        r.paste("Öö".repeat(30).as_str());
        r.press(&["enter", "enter"]); // the second one is Save
        r.sees_not("Who is who?");
        assert_eq!(names(&m), [pair("Speaker 1", "Åsa"), pair("Speaker 3", &"Öö".repeat(20))]);
    }

    #[test]
    fn cancel_saves_nothing() {
        let (mut r, m) = open(two());
        r.type_text("Anna");
        r.press(&["esc"]);
        r.sees_not("Who is who?");
        r.press(&["s"]);
        r.click("Cancel");
        r.sees_not("Who is who?");
        assert_eq!(names(&m), []);
    }

    #[test]
    fn names_are_not_saved_while_the_meeting_is_in_use() {
        let (mut r, m) = open(two());
        let held = store::acquire(&m).unwrap().unwrap();
        r.type_text("Anna");
        r.press(&["ctrl+s"]);
        r.sees("still being processed");
        r.sees("Anna"); // the typed name is kept
        drop(held);
        r.press(&["ctrl+s"]);
        assert_eq!(names(&m), [pair("Speaker 1", "Anna")]);
    }

    #[test]
    fn rematched_speakers_and_edited_transcripts_are_reported() {
        let (mut r, m) = open(two());
        let mut changed = saved(&m);
        changed.speakers[1].1 = "Speaker 1".into();
        store::save_meta(&changed).unwrap();
        r.press(&["ctrl+s"]);
        r.sees("Names not saved:");
        r.sees("Who is who?");

        let (mut r, m) = open(two());
        fs::write(m.transcript_path(), "all mine now\n").unwrap();
        r.type_text("Anna");
        r.press(&["ctrl+s"]);
        r.sees("transcript.md has been edited");
        assert_eq!(fs::read_to_string(m.transcript_path()).unwrap(), "all mine now\n");
        assert_eq!(names(&m), [pair("Speaker 1", "Anna")]);
    }

    #[test]
    fn the_buttons_stay_in_a_small_terminal() {
        let segments =
            (0..8).map(|i| segment(f64::from(i) * 5.0, f64::from(i) * 5.0 + 4.0, i.into(), &"sana ".repeat(60)));
        let (mut r, m) = open(segments.collect());
        r.size = (80, 24);
        r.sees("Speaker 1  spoke 0:04");
        r.sees("sana…");
        for button in ["Save", "Save + rewrite summary", "Cancel"] {
            r.sees(button);
        }
        for _ in 0..7 {
            r.press(&["enter"]);
            r.draw();
        }
        r.sees("name of Speaker 8");
        r.sees("Save + rewrite summary");
        r.type_text("Zoë");
        for width in [1, 2, 5, 20, 80] {
            for height in [1, 2, 3, 8, 24] {
                r.size = (width, height);
                r.draw();
            }
        }
        r.size = (80, 24);
        r.click("Save");
        assert_eq!(names(&m), [pair("Speaker 8", "Zoë")]);
    }

    #[test]
    fn returning_from_save_after_scrolling_up_reveals_the_last_card() {
        let segments: Vec<_> =
            (0..8).map(|i| segment(f64::from(i) * 5.0, f64::from(i) * 5.0 + 4.0, i.into(), "hello there")).collect();
        let (mut r, _) = open(segments);
        r.size = (80, 24);
        // Reach Save via Me(7) so card_form.focus and card_form.revealed are both Id::Me(7).
        for _ in 0..7 {
            r.press(&["enter"]);
            r.draw();
        }
        r.press(&["tab", "tab"]);
        r.sees("▸ Save ◂");
        r.sees("name of Speaker 8");
        // Scroll the card list back to the top while focus remains on Save.
        let wheel = crossterm::event::MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 20,
            row: 10,
            modifiers: KeyModifiers::NONE,
        };
        for _ in 0..20 {
            r.app.input(&Input::Mouse(wheel));
        }
        r.sees("Speaker 1");
        r.sees_not("name of Speaker 8");
        // Shift+Tab moves back to Id::Me(7) (unchanged card_form.focus) and must reveal it.
        r.press(&["backtab"]);
        r.sees("name of Speaker 8");
    }

    #[test]
    fn a_right_click_does_not_take_the_focus_from_the_form_that_gets_the_keys() {
        let (mut r, _) = open(vec![segment(0.0, 4.0, 0, "hello"), segment(5.0, 9.0, 1, "there")]);
        let lines = r.lines();
        let y = lines.iter().position(|l| l.contains("name of Speaker 2")).unwrap();
        let x = lines[y].chars().take_while(|c| *c != 'n').count();
        let kind = MouseEventKind::Down(MouseButton::Right);
        let (column, row) = (x as u16, y as u16);
        r.app.input(&Input::Mouse(crossterm::event::MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }));
        r.type_text("Anna");
        r.sees("Anna");
        // The next stop after the first name is its own switch, then the second name.
        r.press(&["tab", "tab"]);
        r.type_text("Ben");
        r.sees("Anna");
        r.sees("Ben");
    }

    #[test]
    fn long_samples_are_cut_by_characters() {
        let voice = labels::Voice {
            label: "Speaker 1".into(),
            seconds: 61.9,
            sides: [Side::Mic, Side::Call].into(),
            samples: vec![(3700.0, "ä".repeat(181)), (1.0, "ö".repeat(180))],
        };
        let lines: Vec<String> = about(&voice).lines.iter().map(Line::to_string).collect();
        assert_eq!(lines[0], "Speaker 1  spoke 1:01");
        assert_eq!(lines[1], format!(" 1:01:40 {}…", "ä".repeat(179)));
        assert_eq!(lines[2], format!(" 00:01 {}", "ö".repeat(180)));
    }
}
