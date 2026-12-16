//! The `a` overlay for the two tools that need an answer rather than a yes:
//! `AskUserQuestion` (pick options or type one) and `ExitPlanMode` (read the
//! plan, then approve or reject it with feedback).
//!
//! Claude Code ignores a bare "allow" for both; the decision must carry
//! `updatedInput`. `cc-report` builds that from its own uncut copy of the
//! input, so a decision line only holds the answers.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};
use serde_json::{Map, Value, json};

use crate::state::{Ask, State};
use crate::ui::overlay;

pub const QUESTION: &str = "AskUserQuestion";
pub const PLAN: &str = "ExitPlanMode";

/// What a held question or plan is about, for the status label.
pub fn summary(tool: &str, input: Option<&Value>) -> Option<String> {
    let first = |s: &str| {
        let l = s.lines().map(|l| l.trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or("");
        crate::hooks::truncate(l.trim_start_matches("Plan:").trim(), 40)
    };
    let (what, text) = match tool {
        QUESTION => {
            let qs = input.and_then(|i| i.get("questions")).and_then(Value::as_array);
            let text = qs.and_then(|q| q.first()).and_then(|q| q.get("question")).and_then(Value::as_str);
            let n = qs.map_or(1, Vec::len);
            (if n > 1 { format!("{n} questions") } else { "question".into() }, text)
        }
        PLAN => ("plan to approve".into(), input.and_then(|i| i.get("plan")).and_then(Value::as_str)),
        _ => return None,
    };
    Some(match text.map(first) {
        Some(t) if !t.is_empty() => format!("{what}: {t}"),
        _ => what,
    })
}

struct Question {
    text: String,
    header: String,
    /// Label and everything shown below it (description, preview).
    options: Vec<(String, String)>,
    multi: bool,
    /// Highlighted row; `options.len()` is the free-text row.
    cursor: usize,
    picked: Vec<bool>,
    other: String,
}

impl Question {
    fn parse(v: &Value) -> Option<Self> {
        let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let mut options = Vec::new();
        for o in v.get("options")?.as_array()? {
            let below = [s(o, "description"), s(o, "preview")];
            options.push((s(o, "label")?, below.into_iter().flatten().collect::<Vec<_>>().join("\n")));
        }
        Some(Self {
            text: s(v, "question")?,
            header: s(v, "header").unwrap_or_default(),
            multi: v.get("multiSelect").and_then(Value::as_bool).unwrap_or(false),
            cursor: 0,
            picked: vec![false; options.len()],
            other: String::new(),
            options,
        })
    }

    fn typing(&self) -> bool {
        self.cursor == self.options.len()
    }

    /// Same format as Claude Code's own dialog: labels and free text joined by `, `.
    fn answer(&self) -> Option<String> {
        let mut parts: Vec<&str> =
            self.options.iter().zip(&self.picked).filter(|(_, p)| **p).map(|((l, _), _)| l.as_str()).collect();
        if !self.other.trim().is_empty() {
            parts.push(self.other.trim());
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    fn pick(&mut self) {
        if self.multi {
            self.picked[self.cursor] ^= true;
        } else {
            self.picked.fill(false);
            self.picked[self.cursor] = true;
            self.other.clear();
        }
    }

    fn type_char(&mut self, c: char) {
        self.other.push(c);
        if !self.multi {
            self.picked.fill(false);
        }
    }
}

enum Body {
    /// `page == questions.len()` is the review page (several questions only).
    Questions { questions: Vec<Question>, page: usize },
    Plan {
        text: String,
        /// The last line has been on screen.
        seen: bool,
        /// Wrapped `text` and the width it was wrapped for.
        wrapped: (usize, Vec<String>),
    },
}

pub struct Prompt {
    pub sid: String,
    pub name: String,
    ask: Ask,
    body: Body,
    scroll: usize,
    /// Rows of content on screen at the last draw.
    page_rows: usize,
    /// Scroll to the highlighted option on the next draw.
    follow: bool,
    /// Typed reason while rejecting.
    reject: Option<String>,
}

/// What a key press means for the caller.
#[derive(Debug, PartialEq)]
pub enum Step {
    Stay,
    Close,
    /// Decision line for `cc-report`, and what to tell the user.
    Send(Value, &'static str),
}

impl Prompt {
    /// `None` when the input can't be shown well enough to answer it here.
    pub fn new(sid: String, name: String, ask: &Ask) -> Option<Self> {
        let input = ask.input.as_ref();
        let body = match ask.tool.as_str() {
            QUESTION if !ask.truncated => {
                let qs = input?.get("questions")?.as_array()?;
                let questions = qs.iter().map(Question::parse).collect::<Option<Vec<_>>>()?;
                if questions.is_empty() {
                    return None;
                }
                Body::Questions { questions, page: 0 }
            }
            PLAN => {
                let text = input?.get("plan")?.as_str()?.to_string();
                if text.trim().is_empty() {
                    return None;
                }
                Body::Plan { text, seen: false, wrapped: (0, Vec::new()) }
            }
            _ => return None,
        };
        Some(Self { sid, name, ask: ask.clone(), body, scroll: 0, page_rows: 1, follow: true, reject: None })
    }

    /// Still the request the agent waits on? It may have been answered in its
    /// pane, and the next question must not get this one's answer.
    pub fn is_current(&self, state: &State) -> bool {
        state.pending.contains_key(&self.sid)
            && state
                .agents
                .get(&self.sid)
                .and_then(|a| a.ask.as_ref())
                .is_some_and(|a| a.tool == self.ask.tool && a.input == self.ask.input)
    }

    /// Only a plan that was complete and scrolled to its end can be approved.
    fn can_approve(&self) -> bool {
        !self.ask.truncated && matches!(self.body, Body::Plan { seen: true, .. })
    }

    pub fn scroll_by(&mut self, rows: isize) {
        // clamped to the content on draw
        self.scroll = self.scroll.saturating_add_signed(rows);
    }

    pub fn key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if ctrl {
            return if k.code == KeyCode::Char('c') { Step::Close } else { Step::Stay };
        }
        if let Some(why) = &mut self.reject {
            match k.code {
                KeyCode::Esc => self.reject = None,
                KeyCode::Backspace => {
                    why.pop();
                }
                KeyCode::Char(c) => why.push(c),
                KeyCode::Enter => {
                    let plan = matches!(self.body, Body::Plan { .. });
                    let what = if plan { "The user rejected the plan" } else { "The user declined to answer" };
                    let message = match why.trim() {
                        "" => format!("{what}."),
                        why => format!("{what} and said: {why}"),
                    };
                    let done = if plan { "plan rejected" } else { "declined to answer" };
                    return Step::Send(json!({"behavior": "deny", "message": message}), done);
                }
                _ => {}
            }
            return Step::Stay;
        }
        let page = self.page_rows.saturating_sub(1).max(1) as isize;
        match k.code {
            KeyCode::Esc => return Step::Close,
            KeyCode::PageDown => self.scroll_by(page),
            KeyCode::PageUp => self.scroll_by(-page),
            _ => match &mut self.body {
                Body::Plan { .. } => match k.code {
                    KeyCode::Down | KeyCode::Char('j') => self.scroll_by(1),
                    KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
                    KeyCode::Char(' ') => self.scroll_by(page),
                    KeyCode::Char('n') => self.reject = Some(String::new()),
                    KeyCode::Char('y') if self.can_approve() => {
                        return Step::Send(json!({"behavior": "allow"}), "plan approved");
                    }
                    _ => {}
                },
                Body::Questions { .. } => return self.question_key(k.code),
            },
        }
        Step::Stay
    }

    fn question_key(&mut self, code: KeyCode) -> Step {
        let Body::Questions { questions, page } = &mut self.body else { return Step::Stay };
        let n = questions.len();
        // a single question has no review page
        let last = if n > 1 { n } else { 0 };
        let mut to = *page;
        if let Some(q) = questions.get_mut(*page) {
            self.follow = true;
            match code {
                KeyCode::Down => q.cursor = (q.cursor + 1).min(q.options.len()),
                KeyCode::Up => q.cursor = q.cursor.saturating_sub(1),
                KeyCode::Right | KeyCode::Tab => to += 1,
                KeyCode::Left | KeyCode::BackTab => to = to.saturating_sub(1),
                KeyCode::Backspace if q.typing() => {
                    q.other.pop();
                }
                KeyCode::Char(c) if q.typing() => q.type_char(c),
                KeyCode::Char('j') => q.cursor = (q.cursor + 1).min(q.options.len()),
                KeyCode::Char('k') => q.cursor = q.cursor.saturating_sub(1),
                KeyCode::Char('l') => to += 1,
                KeyCode::Char('h') => to = to.saturating_sub(1),
                KeyCode::Char(' ') => q.pick(),
                KeyCode::Char('n') => self.reject = Some(String::new()),
                KeyCode::Enter => {
                    if !q.multi && !q.typing() {
                        q.pick();
                    }
                    // Enter on an empty free-text row must not send an earlier pick
                    let empty_row = !q.multi && q.typing() && q.other.trim().is_empty();
                    if q.answer().is_some() && !empty_row {
                        if n == 1 {
                            return send_answers(questions);
                        }
                        to += 1;
                    }
                }
                _ => {}
            }
        } else {
            match code {
                KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => to = n - 1,
                KeyCode::Char('n') => self.reject = Some(String::new()),
                KeyCode::Enter => match questions.iter().position(|q| q.answer().is_none()) {
                    Some(open) => to = open,
                    None => return send_answers(questions),
                },
                _ => {}
            }
        }
        let to = to.min(last);
        if to != *page {
            *page = to;
            self.scroll = 0;
            self.follow = true;
        }
        Step::Stay
    }
}

fn send_answers(questions: &[Question]) -> Step {
    let answers: Map<String, Value> =
        questions.iter().filter_map(|q| Some((q.text.clone(), q.answer()?.into()))).collect();
    Step::Send(json!({"behavior": "allow", "answers": answers}), "answer sent")
}

/// Word-wrap to `width` columns, keeping line breaks and leading indentation.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.lines() {
        let mut cur = String::new();
        let mut w = 0;
        // byte offset just after the last space that follows a word
        let mut brk = 0;
        for c in line.replace('\t', "    ").chars() {
            let cw = if c.is_ascii() { 1 } else { Span::raw(c.to_string()).width() };
            if w + cw > width && !cur.is_empty() {
                let rest = cur.split_off(if brk > 0 { brk } else { cur.len() });
                out.push(std::mem::replace(&mut cur, rest));
                w = Span::raw(cur.as_str()).width();
                brk = 0;
            }
            cur.push(c);
            w += cw;
            if c == ' ' && !cur.trim().is_empty() {
                brk = cur.len();
            }
        }
        out.push(cur);
    }
    out
}

fn tail(s: &str, width: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    chars[chars.len().saturating_sub(width.saturating_sub(1))..].iter().collect::<String>() + "▏"
}

/// Content lines of a question page and the rows of the highlighted option.
fn question_lines(q: &Question, width: usize) -> (Vec<Line<'static>>, std::ops::Range<usize>) {
    let mut lines: Vec<Line> = wrap(&q.text, width).into_iter().map(|l| Line::from(l).bold()).collect();
    lines.push(Line::from(""));
    let mut cursor = 0..0;
    for i in 0..=q.options.len() {
        let start = lines.len();
        let on = q.picked.get(i).copied().unwrap_or(!q.other.trim().is_empty());
        let mark = match (q.multi, on) {
            (true, true) => "[x]",
            (true, false) => "[ ]",
            (false, true) => "(•)",
            (false, false) => "( )",
        };
        let here = i == q.cursor;
        let style = if here { Style::new().bold().fg(Color::Cyan) } else { Style::new() };
        let lead = format!("{} {mark} ", if here { "❯" } else { " " });
        let (label, below) = match q.options.get(i) {
            Some((l, d)) => (l.clone(), d.as_str()),
            None if here => (format!("Other: {}▏", q.other), ""),
            None if q.other.is_empty() => ("Other (type an answer)".into(), ""),
            None => (format!("Other: {}", q.other), ""),
        };
        for (j, l) in wrap(&label, width.saturating_sub(6)).into_iter().enumerate() {
            let lead = if j == 0 { lead.clone() } else { " ".repeat(6) };
            lines.push(Line::from(format!("{lead}{l}")).style(style));
        }
        lines.extend(
            wrap(below, width.saturating_sub(8)).into_iter().map(|l| Line::from(format!("{}{l}", " ".repeat(8))).dim()),
        );
        if here {
            cursor = start..lines.len();
        }
    }
    (lines, cursor)
}

fn review_lines(questions: &[Question], width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for q in questions {
        lines.extend(wrap(&q.text, width).into_iter().map(Line::from));
        match q.answer() {
            Some(a) => lines
                .extend(wrap(&a, width.saturating_sub(4)).into_iter().map(|l| Line::from(format!("  → {l}")).green())),
            None => lines.push(Line::from("  → not answered").red()),
        }
        lines.push(Line::from(""));
    }
    lines
}

pub fn draw(f: &mut Frame, p: &mut Prompt) {
    let full = f.area();
    let width = full.width.min(100).saturating_sub(4) as usize;
    let mut head: Vec<Line> = Vec::new();
    let mut cursor = None;
    let mut keys = String::new();
    let content: Vec<Line> = match &mut p.body {
        Body::Plan { text, wrapped, .. } => {
            if wrapped.0 != width {
                *wrapped = (width, wrap(text, width));
            }
            Vec::new() // sliced below, a plan can be long
        }
        Body::Questions { questions, page } => {
            if questions.len() > 1 {
                let mut tabs = Vec::new();
                for (i, q) in questions.iter().enumerate() {
                    let done = if q.answer().is_some() { " ✓" } else { "" };
                    let name = if q.header.is_empty() { "Question" } else { &q.header };
                    let tab = Span::raw(format!(" {} {name}{done} ", i + 1));
                    tabs.push(if i == *page { tab.reversed() } else { tab.dark_gray() });
                }
                let review = Span::raw(" Review ");
                tabs.push(if *page == questions.len() { review.reversed() } else { review.dark_gray() });
                head = vec![Line::from(tabs), Line::from("")];
            }
            match questions.get(*page) {
                Some(q) => {
                    let (lines, c) = question_lines(q, width);
                    cursor = Some((q.cursor, c));
                    let enter = if questions.len() > 1 { "next" } else { "send" };
                    keys = match (q.typing(), q.multi) {
                        (true, _) => format!("type your answer · ⏎ {enter} · ↑ options · Esc close"),
                        (_, true) => format!("↑↓ move · Space tick · ⏎ {enter} · n decline · Esc close"),
                        _ => format!("↑↓ move · ⏎ choose and {enter} · n decline · Esc close"),
                    };
                    if questions.len() > 1 {
                        keys = format!("←→ question · {keys}");
                    }
                    lines
                }
                None => {
                    let open = questions.iter().any(|q| q.answer().is_none());
                    let enter = if open { "⏎ go to the open question" } else { "⏎ send answers" };
                    keys = format!("{enter} · ← back · n decline · Esc close");
                    review_lines(questions, width)
                }
            }
        }
    };
    let total = match &p.body {
        Body::Plan { wrapped, .. } => wrapped.1.len(),
        _ => content.len(),
    };
    // borders, blank line and key line; a red note for a cut plan; the reject box
    let cut = p.ask.truncated;
    let chrome = 4 + head.len() + cut as usize + p.reject.is_some() as usize;
    let rows = (full.height as usize).saturating_sub(chrome).max(1);
    if std::mem::take(&mut p.follow)
        && let Some((i, c)) = cursor
    {
        if i == 0 && c.start < rows {
            p.scroll = 0; // the question itself
        } else {
            p.scroll = p.scroll.max(c.end.saturating_sub(rows)).min(c.start);
        }
    }
    p.scroll = p.scroll.min(total.saturating_sub(rows));
    p.page_rows = rows;
    let at_end = p.scroll + rows >= total;

    let mut lines = head;
    if let Body::Plan { wrapped, seen, .. } = &mut p.body {
        *seen |= at_end && full.height as usize > chrome;
        lines.extend(wrapped.1.iter().skip(p.scroll).take(rows).map(|l| Line::from(l.clone())));
    } else {
        lines.extend(content.into_iter().skip(p.scroll).take(rows));
    }
    if matches!(p.body, Body::Plan { .. }) {
        let approve = match (cut, p.can_approve()) {
            (true, _) => "",
            (_, true) => "y approve · ",
            _ => "scroll to the end to approve · ",
        };
        keys = format!("{approve}n reject with feedback · ↑↓/Space scroll · Esc close");
    }
    let more = if at_end { String::new() } else { format!(" ▼ {} more lines", total - p.scroll - rows) };
    lines.push(Line::from(more).yellow());
    if cut {
        lines.push(Line::from("The plan was cut by cc-report: approve it in the agent's pane.").red());
    }
    if let Some(why) = &p.reject {
        let ask = "Feedback: ";
        lines.push(Line::from(vec![Span::raw(ask).bold(), Span::raw(tail(why, width.saturating_sub(ask.len())))]));
        keys = "⏎ reject and send (may be empty) · Esc back".into();
    }
    lines.push(Line::from(keys).dark_gray());

    let (what, color) =
        if matches!(p.body, Body::Plan { .. }) { ("has a plan", Color::Yellow) } else { ("asks", Color::Cyan) };
    let area = overlay(f, 100, lines.len() as u16 + 2);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} {what} ", p.name))
        .title_style(Style::new().bold().fg(color))
        .padding(ratatui::widgets::Padding::horizontal(1));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(tool: &str, input: Value) -> Ask {
        Ask { tool: tool.into(), input: Some(input), truncated: false }
    }

    fn two_questions() -> Value {
        json!({"questions": [
            {"question": "Which color?", "header": "Color", "multiSelect": false, "options": [
                {"label": "Red", "description": "warm"}, {"label": "Blue", "description": "cool"}]},
            {"question": "Which fruits?", "header": "Fruits", "multiSelect": true, "options": [
                {"label": "Apple", "description": "crisp"}, {"label": "Pear"}, {"label": "Plum"}]},
        ]})
    }

    fn open(a: &Ask) -> Prompt {
        Prompt::new("s".into(), "app".into(), a).unwrap()
    }

    fn press(p: &mut Prompt, keys: &[KeyCode]) -> Step {
        keys.iter().map(|k| p.key(KeyEvent::from(*k))).last().unwrap()
    }

    fn chars(p: &mut Prompt, s: &str) {
        for c in s.chars() {
            assert_eq!(p.key(KeyEvent::from(KeyCode::Char(c))), Step::Stay);
        }
    }

    fn screen(p: &mut Prompt, w: u16, h: u16) -> String {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, p)).unwrap();
        let cells = &t.backend().buffer().content;
        cells.chunks(w as usize).map(|r| r.iter().map(|c| c.symbol()).collect::<String>() + "\n").collect()
    }

    use KeyCode::{Backspace, Char, Down, Enter, Esc, Left, PageDown, Right, Up};

    #[test]
    fn answers_several_questions() {
        let mut p = open(&ask(QUESTION, two_questions()));
        let s = screen(&mut p, 80, 24);
        assert!(
            s.contains("Which color?") && s.contains("warm") && s.contains("1 Color") && s.contains("Other"),
            "{s}"
        );
        press(&mut p, &[Down, Enter]);
        let s = screen(&mut p, 80, 24);
        assert!(s.contains("Which fruits?") && s.contains("1 Color ✓"), "{s}");
        // nothing ticked: Enter stays here
        assert_eq!(press(&mut p, &[Enter]), Step::Stay);
        assert!(screen(&mut p, 80, 24).contains("Which fruits?"));
        press(&mut p, &[Char(' '), Down, Down, Char(' '), Down]);
        chars(&mut p, "no kiwi jn");
        press(&mut p, &[Backspace, Enter]);
        let s = screen(&mut p, 80, 24);
        assert!(s.contains("→ Blue") && s.contains("→ Apple, Plum, no kiwi j") && s.contains("send answers"), "{s}");
        let sent = json!({"behavior": "allow",
            "answers": {"Which color?": "Blue", "Which fruits?": "Apple, Plum, no kiwi j"}});
        assert_eq!(press(&mut p, &[Enter]), Step::Send(sent, "answer sent"));
    }

    #[test]
    fn review_sends_nothing_while_a_question_is_open() {
        let mut p = open(&ask(QUESTION, two_questions()));
        press(&mut p, &[Enter, Right]);
        assert!(screen(&mut p, 80, 24).contains("not answered"));
        assert_eq!(press(&mut p, &[Enter]), Step::Stay);
        assert!(screen(&mut p, 80, 24).contains("Space tick"), "back at the open question");
        assert_eq!(press(&mut p, &[Left, Esc]), Step::Close);
    }

    #[test]
    fn single_question_sends_on_enter_and_free_text_replaces_the_pick() {
        let mut one = two_questions();
        one["questions"].as_array_mut().unwrap().truncate(1);
        let a = ask(QUESTION, one);
        let sent = |v: &str| Step::Send(json!({"behavior": "allow", "answers": {"Which color?": v}}), "answer sent");
        assert_eq!(press(&mut open(&a), &[Enter]), sent("Red"));

        let mut p = open(&a);
        // an empty free-text row sends nothing, not the earlier pick
        assert_eq!(press(&mut p, &[Char(' '), Down, Down, Enter]), Step::Stay);
        chars(&mut p, "teal");
        assert_eq!(press(&mut p, &[Enter]), sent("teal"));
        // and picking an option drops the text
        assert_eq!(press(&mut p, &[Up, Enter]), sent("Blue"));
    }

    #[test]
    fn declines_with_a_reason() {
        let mut p = open(&ask(QUESTION, two_questions()));
        press(&mut p, &[Char('n')]);
        chars(&mut p, "ask later");
        let sent = json!({"behavior": "deny", "message": "The user declined to answer and said: ask later"});
        assert_eq!(press(&mut p, &[Enter]), Step::Send(sent, "declined to answer"));
    }

    #[test]
    fn highlighted_option_stays_on_screen() {
        let options: Vec<Value> =
            (0..4).map(|i| json!({"label": format!("Option {i}"), "description": "word ".repeat(60)})).collect();
        let mut p = open(&ask(QUESTION, json!({"questions": [{"question": "Q?", "options": options}]})));
        assert!(screen(&mut p, 50, 14).contains("Q?"));
        for i in 1..4 {
            press(&mut p, &[Down]);
            let s = screen(&mut p, 50, 14);
            assert!(s.contains(&format!("❯ ( ) Option {i}")), "{s}");
        }
    }

    #[test]
    fn plan_needs_reading_to_the_end() {
        let plan: String = (1..=60).map(|i| format!("{i}. step\n")).collect();
        let mut p = open(&ask(PLAN, json!({"plan": plan, "planFilePath": "/p.md"})));
        let s = screen(&mut p, 80, 24);
        assert!(s.contains("1. step") && !s.contains("60. step") && s.contains("scroll to the end"), "{s}");
        assert_eq!(press(&mut p, &[Char('y')]), Step::Stay);
        for _ in 0..4 {
            press(&mut p, &[PageDown]);
            screen(&mut p, 80, 24);
        }
        assert!(screen(&mut p, 80, 24).contains("60. step"));
        assert_eq!(press(&mut p, &[Char('y')]), Step::Send(json!({"behavior": "allow"}), "plan approved"));
    }

    #[test]
    fn plan_rejected_with_feedback() {
        let mut p = open(&ask(PLAN, json!({"plan": "# Short"})));
        press(&mut p, &[Char('n')]);
        chars(&mut p, "yes but smaller");
        assert!(screen(&mut p, 80, 24).contains("Feedback: yes but smaller▏"));
        let sent = json!({"behavior": "deny", "message": "The user rejected the plan and said: yes but smaller"});
        assert_eq!(press(&mut p, &[Enter]), Step::Send(sent, "plan rejected"));
        let sent = json!({"behavior": "deny", "message": "The user rejected the plan."});
        assert_eq!(press(&mut open(&p.ask), &[Char('n'), Enter]), Step::Send(sent, "plan rejected"));
    }

    #[test]
    fn cut_or_unreadable_input_is_never_allowed() {
        let mut a = ask(PLAN, json!({"plan": "cut"}));
        a.truncated = true;
        let mut p = open(&a);
        assert!(screen(&mut p, 80, 24).contains("was cut"));
        assert_eq!(press(&mut p, &[Char('y')]), Step::Stay);
        let new = |a: &Ask| Prompt::new("s".into(), "app".into(), a).is_none();
        assert!(new(&ask(PLAN, json!({}))) && new(&ask(PLAN, json!({"plan": " "}))));
        assert!(new(&ask(QUESTION, json!({"questions": []}))) && new(&ask(QUESTION, json!({"questions": [{}]}))));
        let mut a = ask(QUESTION, two_questions());
        a.truncated = true;
        assert!(new(&a));
    }

    #[test]
    fn closes_when_the_request_was_replaced() {
        let ev = |name: &str, plan: &str| {
            serde_json::from_value::<crate::hooks::HookEvent>(json!({"session_id": "s", "hook_event_name": name,
                "tool_name": PLAN, "tool_input": {"plan": plan}}))
            .unwrap()
        };
        let mut st = State::new(Default::default(), false, None);
        let (tx, _rx) = std::sync::mpsc::channel();
        st.hold(ev("PermissionRequest", "one"), tx.clone());
        let p = open(st.agents["s"].ask.as_ref().unwrap());
        assert!(p.is_current(&st));
        st.apply_hook(ev("PostToolUse", "one"));
        assert!(!p.is_current(&st));
        st.hold(ev("PermissionRequest", "two"), tx);
        assert!(!p.is_current(&st));
    }

    #[test]
    fn wraps_words_and_keeps_indentation() {
        assert_eq!(wrap("one two three\n\n  - x", 8), ["one two ", "three", "", "  - x"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("日本語", 4), ["日本", "語"]);
    }

    #[test]
    fn summarizes_for_the_status_label() {
        let s = |t: &str, i: Value| summary(t, Some(&i));
        assert_eq!(s(QUESTION, two_questions()).unwrap(), "2 questions: Which color?");
        assert_eq!(s(PLAN, json!({"plan": "\n# Plan: Add login\n\nx"})).unwrap(), "plan to approve: Add login");
        assert_eq!(s(PLAN, json!({})).unwrap(), "plan to approve");
        assert_eq!(s("Bash", json!({})), None);
    }
}
