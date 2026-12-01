use std::iter::Peekable;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use super::adf::{
    Block, CodeText, Document, Heading, Inline, Language, Link, ListItem, Mark, Order,
};

// Leave space for the TWG envelope under serde_json's read depth limit.
const MAX_NESTING: usize = 24;

pub(super) fn to_adf(markdown: &str) -> Result<Document, String> {
    let document = parse(markdown)?;
    let rendered = document.clone().into_markdown()?;
    if parse(&rendered)? != document {
        return Err("body cannot round-trip between Markdown and Jira ADF".into());
    }
    Ok(document)
}

fn parse(markdown: &str) -> Result<Document, String> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH;
    let content = Markdown(Parser::new_ext(markdown, options).peekable()).blocks(None, 0)?;
    if content.is_empty() && !markdown.trim().is_empty() {
        return Err("body has no renderable Markdown content".into());
    }
    Ok(Document::new(content))
}

struct Markdown<'a>(Peekable<Parser<'a>>);

impl Markdown<'_> {
    fn blocks(&mut self, end: Option<TagEnd>, depth: usize) -> Result<Vec<Block>, String> {
        if depth > MAX_NESTING {
            return Err("too many nested lists or block quotes".into());
        }
        let mut blocks = Vec::new();
        loop {
            let block = match self.0.next() {
                Some(Event::End(tag)) if end == Some(tag) => break,
                None if end.is_none() => break,
                Some(Event::Rule) => Block::Rule,
                Some(Event::Start(Tag::Paragraph)) => {
                    let content = self.inlines()?;
                    self.finish(TagEnd::Paragraph)?;
                    Block::Paragraph { content }
                }
                Some(Event::Start(Tag::Heading { level, .. })) => {
                    let content = self.inlines()?;
                    self.finish(TagEnd::Heading(level))?;
                    Block::Heading {
                        attrs: Heading { level: level as u8 },
                        content,
                    }
                }
                Some(Event::Start(Tag::BlockQuote(None))) => {
                    Block::blockquote(self.blocks(Some(TagEnd::BlockQuote(None)), depth + 1)?)?
                }
                Some(Event::Start(Tag::List(order))) => self.list(order, depth + 1)?,
                Some(Event::Start(Tag::CodeBlock(kind))) => self.code_block(kind)?,
                event => return Err(unsupported(event.as_ref())),
            };
            blocks.push(block);
        }
        Ok(blocks)
    }

    fn list(&mut self, order: Option<u64>, depth: usize) -> Result<Block, String> {
        let mut items = Vec::new();
        while let Some(Event::Start(Tag::Item)) = self.0.peek() {
            self.0.next();
            // The parser skips paragraph events in tight lists.
            let leading_inlines = self.inlines()?;
            let mut blocks = self.blocks(Some(TagEnd::Item), depth)?;
            if !leading_inlines.is_empty() {
                blocks.insert(
                    0,
                    Block::Paragraph {
                        content: leading_inlines,
                    },
                );
            }
            items.push(ListItem::new(blocks)?);
        }
        self.finish(TagEnd::List(order.is_some()))?;
        Ok(match order {
            Some(order) => Block::OrderedList {
                attrs: Order {
                    order: u32::try_from(order)
                        .map_err(|_| "orderedList number outside Markdown range")?,
                },
                content: items,
            },
            None => Block::BulletList { content: items },
        })
    }

    fn code_block(&mut self, kind: CodeBlockKind<'_>) -> Result<Block, String> {
        let mut code = String::new();
        while let Some(Event::Text(text)) = self.0.peek() {
            code.push_str(text);
            self.0.next();
        }
        self.finish(TagEnd::CodeBlock)?;
        let content = if code.is_empty() {
            Vec::new()
        } else {
            vec![CodeText::Text { text: code }]
        };
        let language = match kind {
            CodeBlockKind::Fenced(language) if !language.is_empty() => Some(language.into_string()),
            _ => None,
        };
        Ok(Block::Code {
            attrs: Language { language },
            content,
        })
    }

    fn inlines(&mut self) -> Result<Vec<Inline>, String> {
        let mut content = Vec::new();
        let mut marks = Vec::new();
        while let Some(event) = self.0.peek() {
            match event {
                Event::Text(text) => push_text(&mut content, text, &marks, false),
                Event::Code(code) => push_text(&mut content, code, &marks, true),
                Event::SoftBreak => push_text(&mut content, " ", &marks, false),
                Event::HardBreak if marks.is_empty() => {
                    content.push(Inline::HardBreak);
                }
                Event::Start(Tag::Emphasis) => push_mark(&mut marks, Mark::Em)?,
                Event::Start(Tag::Strong) => push_mark(&mut marks, Mark::Strong)?,
                Event::Start(Tag::Link {
                    dest_url, title, ..
                }) => {
                    let attrs = Link {
                        href: dest_url.to_string(),
                        title: (!title.is_empty()).then(|| title.to_string()),
                    };
                    push_mark(&mut marks, Mark::Link { attrs })?;
                }
                Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Link) => {
                    marks.pop();
                }
                _ => break,
            }
            self.0.next();
        }
        if !marks.is_empty() {
            return Err(unsupported(self.0.peek()));
        }
        Ok(content)
    }

    fn finish(&mut self, tag: TagEnd) -> Result<(), String> {
        match self.0.next() {
            Some(Event::End(end)) if end == tag => Ok(()),
            event => Err(unsupported(event.as_ref())),
        }
    }
}

fn push_mark(marks: &mut Vec<Mark>, mark: Mark) -> Result<(), String> {
    if marks.iter().any(|existing| existing.same_kind(&mark)) {
        return Err("nested Markdown spans of the same kind".into());
    }
    marks.push(mark);
    Ok(())
}

fn push_text(content: &mut Vec<Inline>, text: &str, marks: &[Mark], code: bool) {
    let mut marks = marks.to_vec();
    if code {
        marks.push(Mark::Code);
    }
    marks.sort_unstable_by_key(Mark::wire_order);
    // Keep code span boundaries for the round-trip check.
    if !code
        && let Some(Inline::Text {
            text: previous,
            marks: previous_marks,
        }) = content.last_mut()
        && *previous_marks == marks
    {
        previous.push_str(text);
        return;
    }
    content.push(Inline::Text {
        text: text.to_owned(),
        marks,
    });
}

fn unsupported(event: Option<&Event<'_>>) -> String {
    let kind = match event {
        Some(Event::Start(tag)) => match tag {
            Tag::FootnoteDefinition(_) => "footnote",
            Tag::Table(_) => "table",
            Tag::HtmlBlock => "HTML",
            Tag::Strikethrough => "strikethrough",
            Tag::Image { .. } => "image",
            _ => "block or span",
        },
        Some(Event::TaskListMarker(_)) => "task list",
        Some(Event::FootnoteReference(_)) => "footnote",
        Some(Event::InlineHtml(_) | Event::Html(_)) => "HTML",
        Some(Event::HardBreak) => "hard break inside a marked span",
        _ => "block or span",
    };
    format!("unsupported Markdown {kind}")
}
