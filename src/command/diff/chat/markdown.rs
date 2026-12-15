use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::prelude::*;

use crate::command::diff::{highlight::FileHighlighter, theme};

// Keep logical lines independent of the viewport. Resizing rewraps the
// transcript without reparsing Markdown or highlighting the code again.
pub(super) enum Row {
    Text(Line<'static>),
    Quote(Line<'static>),
    Rule,
    Code {
        language: String,
        lines: Vec<Line<'static>>,
    },
}

#[derive(Default)]
struct Document {
    rows: Vec<Row>,
    line: Line<'static>,
    quotes: usize,
    space: bool,
}

impl Document {
    fn push(&mut self, row: Row) {
        if self.space && !self.rows.is_empty() {
            self.rows.push(Row::Text(Line::default()));
        }
        self.space = false;
        self.rows.push(row);
    }

    fn flush(&mut self) {
        let line = std::mem::take(&mut self.line);
        if !line.spans.is_empty() {
            self.push(if self.quotes > 0 {
                Row::Quote(line)
            } else {
                Row::Text(line)
            });
        }
    }
}

pub(super) fn parse(text: &str) -> Vec<Row> {
    let t = theme::get();
    let accent = Style::new().fg(t.ui.border_focused);
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
    let mut events = Parser::new_ext(text, options).into_offset_iter();
    let mut doc = Document::default();
    let mut lists = Vec::new();
    let mut styles = vec![Style::new()];
    let mut link = None;
    while let Some((event, range)) = events.next() {
        let style = *styles.last().unwrap();
        match event {
            Event::Start(Tag::Heading { .. }) => {
                doc.line.style = Style::new().fg(t.ui.highlight).bold();
            }
            Event::End(TagEnd::Heading(_) | TagEnd::Paragraph) => {
                doc.flush();
                doc.space = true;
            }
            Event::Start(Tag::BlockQuote(_)) => doc.quotes += 1,
            Event::End(TagEnd::BlockQuote(_)) => {
                doc.flush();
                doc.quotes -= 1;
                doc.space = true;
            }
            Event::Start(Tag::List(start)) => {
                doc.flush();
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                doc.space = lists.is_empty();
            }
            Event::Start(Tag::Item) => {
                let indent = "  ".repeat(lists.len().saturating_sub(1));
                let marker = match lists.last_mut() {
                    Some(Some(number)) => {
                        let label = format!("{number}.");
                        *number += 1;
                        label
                    }
                    _ => "•".into(),
                };
                doc.line
                    .push_span(Span::styled(format!("{indent}{marker} "), accent));
            }
            Event::End(TagEnd::Item) | Event::SoftBreak | Event::HardBreak => doc.flush(),
            Event::TaskListMarker(done) => doc.line.push_span(if done { "☑ " } else { "☐ " }),
            Event::Start(Tag::Emphasis) => styles.push(style.italic()),
            Event::Start(Tag::Strong) => styles.push(style.bold()),
            Event::Start(Tag::Strikethrough) => styles.push(style.crossed_out()),
            Event::Start(Tag::Link { dest_url, .. }) => {
                link = Some(dest_url);
                styles.push(style.patch(accent).underlined());
            }
            Event::End(TagEnd::Link) => {
                styles.pop();
                if let Some(url) = link.take() {
                    if !doc
                        .line
                        .spans
                        .last()
                        .is_some_and(|s| s.content == url.as_ref())
                    {
                        doc.line
                            .push_span(Span::styled(format!(" ({url})"), t.ui.text_muted));
                    }
                }
            }
            Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough) => {
                styles.pop();
            }
            Event::Code(code) => doc.line.push_span(Span::styled(
                code.into_string(),
                style.fg(t.ui.border_focused).bg(t.diff.context_bg),
            )),
            Event::Text(value) | Event::InlineHtml(value) => {
                doc.line.push_span(Span::styled(value.into_string(), style));
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                doc.flush();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                let mut code = String::new();
                for (part, _) in events.by_ref() {
                    match part {
                        Event::Text(value) => code.push_str(&value),
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                let lines = highlight(&code, &language);
                doc.push(Row::Code { language, lines });
                doc.space = true;
            }
            Event::Start(Tag::Table(_)) => {
                // Preserve table alignment and literal cell contents.
                for line in text[range].lines() {
                    doc.push(Row::Text(Line::from(line.to_owned())));
                }
                events
                    .by_ref()
                    .find(|(e, _)| matches!(e, Event::End(TagEnd::Table)));
                doc.space = true;
            }
            Event::Rule => {
                doc.push(Row::Rule);
                doc.space = true;
            }
            _ => {}
        }
    }
    doc.flush();
    doc.rows
}

fn highlight(code: &str, language: &str) -> Vec<Line<'static>> {
    let language = language.to_ascii_lowercase();
    let extension = match language.as_str() {
        "rust" => "rs",
        "typescript" => "ts",
        "javascript" => "js",
        "python" => "py",
        "golang" => "go",
        "shell" => "sh",
        "markdown" => "md",
        "csharp" | "c#" => "cs",
        "c++" => "cpp",
        "ruby" => "rb",
        "elixir" => "ex",
        other => other,
    };
    let highlighter = FileHighlighter::new(code, &format!("block.{extension}"));
    code.lines()
        .enumerate()
        .map(|(i, text)| {
            let spans = highlighter.get_line_spans(i + 1, Some(theme::get().diff.context_bg));
            if spans.is_empty() {
                Line::from(text.to_owned())
            } else {
                Line::from(spans)
            }
        })
        .collect()
}
