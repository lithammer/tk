use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

pub(super) fn to_markdown(value: Value) -> Result<String, String> {
    if value.is_null() || value.as_str() == Some("") {
        return Ok(String::new());
    }
    let doc = Document::deserialize(value).map_err(|err| err.to_string())?;
    if doc.kind != "doc" || doc.version != 1 {
        return Err(format!("{} version {}", doc.kind, doc.version));
    }
    blocks(doc.content)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    #[serde(default)]
    content: Vec<Block>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum Block {
    Paragraph {
        #[serde(default)]
        content: Vec<Inline>,
    },
    Heading {
        attrs: Heading,
        #[serde(default)]
        content: Vec<Inline>,
    },
    BulletList {
        content: Vec<ListItem>,
    },
    OrderedList {
        #[serde(default)]
        attrs: Order,
        content: Vec<ListItem>,
    },
    Blockquote {
        content: Vec<Block>,
    },
    #[serde(rename = "codeBlock")]
    Code {
        #[serde(default)]
        attrs: Language,
        #[serde(default)]
        content: Vec<CodeText>,
    },
    Rule,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Heading {
    level: u8,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Order {
    order: u32,
}

impl Default for Order {
    fn default() -> Self {
        Self { order: 1 }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Language {
    language: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum ListItem {
    ListItem { content: Vec<Block> },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum CodeText {
    Text { text: String },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum Inline {
    Text {
        text: String,
        #[serde(default)]
        marks: Vec<Mark>,
    },
    HardBreak,
}

// Sort links first so one link can span adjacent text with different marks.
#[derive(Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
enum Mark {
    Link { attrs: Link },
    Strong,
    Em,
    Code,
}

#[derive(Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Link {
    href: String,
    title: Option<String>,
}

fn blocks(content: Vec<Block>) -> Result<String, String> {
    let mut rendered = Vec::new();
    let mut previous_list = None;
    for block in content {
        let list_kind = match &block {
            Block::BulletList { .. } => Some("bulletList"),
            Block::OrderedList { .. } => Some("orderedList"),
            _ => None,
        };
        if let Some(kind) = list_kind
            && list_kind == previous_list
        {
            // A blank line still lets Markdown merge lists of the same kind.
            return Err(format!("adjacent {kind} blocks"));
        }
        let markdown = match block {
            Block::Paragraph { content } => inlines(content, true)?,
            Block::Heading { attrs, content } if (1..=6).contains(&attrs.level) => {
                let line = inlines(content, false)?;
                format!("{} {line}", "#".repeat(attrs.level.into()))
            }
            Block::Heading { .. } => return Err("heading level".into()),
            Block::BulletList { content } => list(content, None)?,
            Block::OrderedList { attrs, content } => list(content, Some(attrs.order))?,
            Block::Blockquote { content } => blocks(content)?
                .split('\n')
                .map(|line| format!("> {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
            Block::Code { attrs, content } => code_block(&attrs, &content)?,
            Block::Rule => "***".into(),
        };
        if !markdown.is_empty() {
            rendered.push(markdown);
            previous_list = list_kind;
        }
    }
    Ok(rendered.join("\n\n"))
}

fn list(items: Vec<ListItem>, order: Option<u32>) -> Result<String, String> {
    if items.is_empty() {
        return Err("list without items".into());
    }
    let mut rendered = Vec::new();
    for (index, ListItem::ListItem { content }) in items.into_iter().enumerate() {
        if !matches!(content.first(), Some(Block::Paragraph { .. })) {
            return Err("listItem without a leading paragraph".into());
        }
        let prefix = if let Some(order) = order {
            let number = u32::try_from(index)
                .ok()
                .and_then(|index| order.checked_add(index))
                .filter(|number| *number <= 999_999_999)
                .ok_or("orderedList number outside Markdown range")?;
            format!("{number}. ")
        } else {
            "- ".into()
        };
        let markdown = blocks(content)?;
        let mut lines = markdown.split('\n');
        let mut item = format!("{prefix}{}", lines.next().unwrap_or_default());
        let indent = " ".repeat(prefix.len());
        for line in lines {
            item.push('\n');
            if !line.is_empty() {
                item.push_str(&indent);
                item.push_str(line);
            }
        }
        rendered.push(item);
    }
    Ok(rendered.join("\n"))
}

fn code_block(attrs: &Language, content: &[CodeText]) -> Result<String, String> {
    let language = attrs.language.as_deref().unwrap_or_default();
    if !language
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_+-.#".contains(&byte))
    {
        return Err("codeBlock language".into());
    }
    let code: String = content
        .iter()
        .map(|CodeText::Text { text }| text.as_str())
        .collect();
    if code
        .chars()
        .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    {
        return Err("codeBlock control character".into());
    }
    let fence = backtick_delimiter(&code, 3);
    let end = if code.is_empty() || code.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Ok(format!("{fence}{language}\n{code}{end}{fence}"))
}

fn backtick_delimiter(text: &str, minimum: usize) -> String {
    let longest = text
        .split(|ch| ch != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    "`".repeat(minimum.max(longest + 1))
}

fn inlines(content: Vec<Inline>, allow_breaks: bool) -> Result<String, String> {
    let mut output = String::new();
    let mut line: Vec<(Vec<Mark>, String)> = Vec::new();
    for inline in content {
        match inline {
            Inline::HardBreak if allow_breaks && !line.is_empty() => {
                output.push_str(&render_runs(&line, 0)?);
                output.push_str("\\\n");
                line.clear();
            }
            Inline::HardBreak => return Err("hardBreak outside a paragraph line".into()),
            Inline::Text { text, mut marks } => {
                if text.chars().any(|ch| ch.is_control() && ch != '\t') {
                    return Err("text control character".into());
                }
                marks.sort_unstable();
                if marks.windows(2).any(|pair| {
                    std::mem::discriminant(&pair[0]) == std::mem::discriminant(&pair[1])
                }) {
                    return Err("duplicate text mark".into());
                }
                if let Some((previous, run)) = line.last_mut()
                    && *previous == marks
                {
                    run.push_str(&text);
                } else {
                    line.push((marks, text));
                }
            }
        }
    }
    if output.ends_with('\n') && line.is_empty() {
        return Err("hardBreak at the end of a paragraph".into());
    }
    output.push_str(&render_runs(&line, 0)?);
    Ok(output)
}

fn render_runs(runs: &[(Vec<Mark>, String)], depth: usize) -> Result<String, String> {
    let mut output = String::new();
    let mut cursor = 0;
    while let Some((marks, text)) = runs.get(cursor) {
        let Some(mark) = marks.get(depth) else {
            output.push_str(&escape_text(text, depth == 0 && cursor == 0));
            cursor += 1;
            continue;
        };
        let count = runs[cursor..]
            .iter()
            .take_while(|(marks, _)| marks.get(depth) == Some(mark))
            .count();
        let group = &runs[cursor..cursor + count];
        match mark {
            Mark::Code => {
                let delimiter = backtick_delimiter(text, 1);
                // CommonMark strips one ASCII space at each end when the
                // code span has spaces at both ends and non-space text.
                let pad = if text.starts_with('`')
                    || text.ends_with('`')
                    || (text.starts_with(' ')
                        && text.ends_with(' ')
                        && text.bytes().any(|byte| byte != b' '))
                {
                    " "
                } else {
                    ""
                };
                if text.is_empty()
                    || text.contains('\t')
                    || !matches!(
                        marks.as_slice(),
                        [Mark::Code] | [Mark::Link { .. }, Mark::Code]
                    )
                {
                    return Err("code mark with unsupported content or formatting".into());
                }
                let _ = write!(output, "{delimiter}{pad}{text}{pad}{delimiter}");
            }
            Mark::Strong | Mark::Em => {
                let delimiter = if matches!(mark, Mark::Strong) {
                    "**"
                } else {
                    "*"
                };
                let span = render_runs(group, depth + 1)?;
                let trimmed_start = span.trim_start_matches(is_markdown_whitespace);
                let trimmed = trimmed_start.trim_end_matches(is_markdown_whitespace);
                if trimmed.is_empty() {
                    return Err("empty emphasis span".into());
                }
                let start = span.len() - trimmed_start.len();
                let trailing = &span[start + trimmed.len()..];
                let next = runs.get(cursor + count);
                let before = if start == 0 {
                    output.chars().next_back()
                } else {
                    Some(' ')
                };
                let after = if trailing.is_empty() {
                    next.and_then(|(_, text)| text.chars().next())
                } else {
                    Some(' ')
                };
                if before == Some('*')
                    || (trailing.is_empty()
                        && next.is_some_and(|(marks, text)| {
                            matches!(marks.get(depth), Some(Mark::Strong | Mark::Em))
                                && !text.starts_with(is_markdown_whitespace)
                        }))
                    || !can_delimit_emphasis(before, trimmed.trim_start_matches('*').chars().next())
                    || !can_delimit_emphasis(
                        after,
                        trimmed.trim_end_matches('*').chars().next_back(),
                    )
                {
                    return Err("emphasis at an unsupported span boundary".into());
                }
                output.push_str(&escape_text(
                    &span[..start],
                    depth == 0 && output.is_empty(),
                ));
                output.push_str(delimiter);
                output.push_str(trimmed);
                output.push_str(delimiter);
                output.push_str(trailing);
            }
            Mark::Link { attrs } => {
                let label = render_runs(group, depth + 1)?;
                if output.ends_with('!') {
                    output.insert(output.len() - 1, '\\');
                }
                output.push_str(&attrs.markdown(&label)?);
            }
        }
        cursor += count;
    }
    Ok(output)
}

fn can_delimit_emphasis(outside: Option<char>, inside: Option<char>) -> bool {
    inside.is_some_and(|ch| !is_markdown_whitespace(ch))
        && (!inside.is_some_and(is_markdown_punctuation)
            || outside.is_none_or(|ch| is_markdown_whitespace(ch) || is_markdown_punctuation(ch)))
}

// CommonMark uses Unicode space separators plus these four ASCII controls.
fn is_markdown_whitespace(ch: char) -> bool {
    static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A[\p{Zs}\t\n\x0C\r]\z").expect("valid CommonMark whitespace pattern")
    });
    WHITESPACE.is_match(ch.encode_utf8(&mut [0; 4]))
}

fn is_markdown_punctuation(ch: char) -> bool {
    static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\A[\p{P}\p{S}]\z").expect("valid CommonMark punctuation pattern")
    });
    PUNCTUATION.is_match(ch.encode_utf8(&mut [0; 4]))
}

impl Link {
    fn markdown(&self, label: &str) -> Result<String, String> {
        if self.href.is_empty()
            || self
                .href
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>'))
        {
            return Err("link href".into());
        }
        let href = self.href.replace('\\', "\\\\").replace('&', "\\&");
        let title = match &self.title {
            None => String::new(),
            Some(title) if title.chars().any(char::is_control) => return Err("link title".into()),
            Some(title) => format!(
                " \"{}\"",
                title
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('&', "\\&")
            ),
        };
        Ok(format!("[{label}](<{href}>{title})"))
    }
}

fn escape_text(text: &str, line_start: bool) -> String {
    let mut output = String::new();
    let leading = text.len() - text.trim_start_matches([' ', '\t']).len();
    let after_digits = text[leading..].trim_start_matches(|ch: char| ch.is_ascii_digit());
    let list_marker = text.len() - after_digits.len();
    for (index, ch) in text.char_indices() {
        if line_start && index < leading {
            output.push_str(if ch == ' ' { "&#32;" } else { "&#9;" });
            continue;
        }
        if matches!(
            ch,
            '\\' | '*' | '_' | '`' | '[' | ']' | '<' | '>' | '&' | '~' | '|' | '#'
        ) || (line_start && index == leading && matches!(ch, '-' | '+' | '='))
            || (line_start
                && index == list_marker
                && matches!(ch, '.' | ')')
                && list_marker > leading)
        {
            output.push('\\');
        }
        output.push(ch);
    }
    output
}
