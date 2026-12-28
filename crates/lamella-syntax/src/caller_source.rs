//! Retain the spelling and locations of calls when parsing a source file
//! (ECMA-334 5th ed 22.5.5, Caller-info attributes).

use crate::lexer::{self, LexOptions, LineDirective, Tokenized};
use crate::parser::ParsedCompilationUnit;
use crate::span::Span;
use crate::token::{InterpolatedPart, Punctuator, Token, TokenKind};
use crate::version::LanguageVersion;
#[cfg(not(target_has_atomic = "ptr"))]
use alloc::rc::Rc as Shared;
#[cfg(target_has_atomic = "ptr")]
use alloc::sync::Arc as Shared;
use alloc::{boxed::Box, vec::Vec};

/// The syntax tree and the binder share one copy of the text and its indexes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerSource {
    file: Shared<File>,
    path: Option<Box<str>>,
}

#[derive(Debug, PartialEq, Eq)]
struct File {
    text: Box<str>,
    starts: Vec<u32>,
    directives: Vec<LineDirective>,
    argument_lists: Vec<Span>,
    initialized_members: Vec<Span>,
}

pub(crate) fn tokenize(text: &str, options: LexOptions) -> (Tokenized, Option<CallerSource>) {
    if options.version < LanguageVersion::CSharp5 {
        return (lexer::tokenize_with(text, options), None);
    }
    let directives = lexer::line_directives(text, &options);
    let tokens = lexer::tokenize_with(text, options);
    let mut starts = alloc::vec![0];
    for (index, c) in text.char_indices() {
        if lexer::is_new_line(c) && !(c == '\r' && text.as_bytes().get(index + 1) == Some(&b'\n')) {
            starts.push((index + c.len_utf8()) as u32);
        }
    }
    let mut argument_lists = Vec::new();
    let mut initialized_members = Vec::new();
    collect_arguments(
        &tokens.tokens,
        &mut argument_lists,
        &mut initialized_members,
    );
    let file = File {
        text: text.into(),
        starts,
        directives,
        argument_lists,
        initialized_members,
    };
    (
        tokens,
        Some(CallerSource {
            file: Shared::new(file),
            path: None,
        }),
    )
}

// Store pairs in closing order. The end of a call or indexer access
// identifies the right pair even when an argument contains another call.
fn collect_arguments(tokens: &[Token], pairs: &mut Vec<Span>, members: &mut Vec<Span>) {
    let mut stack = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match &token.kind {
            TokenKind::Punctuator(Punctuator::OpenBrace) => {
                let mut before = tokens[..index].iter().rev().filter(|t| !t.is_trivia());
                if let Some(eq) = before.next()
                    && matches!(eq.kind, TokenKind::Punctuator(Punctuator::Equals))
                    && let Some(member) = before.next()
                    && matches!(member.kind, TokenKind::Identifier(_))
                {
                    members.push(member.span);
                }
            }
            TokenKind::Punctuator(Punctuator::OpenParen | Punctuator::OpenBracket) => {
                stack.push(token.span.start)
            }
            TokenKind::Punctuator(Punctuator::CloseParen | Punctuator::CloseBracket) => {
                if let Some(start) = stack.pop() {
                    pairs.push(Span::new(start, token.span.end));
                }
            }
            TokenKind::InterpolatedString(string) => {
                for part in &string.parts {
                    if let InterpolatedPart::Hole(hole) = part {
                        collect_arguments(&hole.tokens, pairs, members);
                        collect_arguments(&hole.alignment, pairs, members);
                    }
                }
            }
            _ => {}
        }
    }
}

impl ParsedCompilationUnit {
    /// The caller path is the input name exactly as supplied to the
    /// compiler, unless a line directive supplies another name (ECMA-334
    /// 5th ed 22.5.5.3, The CallerFilePath attribute).
    #[must_use]
    pub fn with_caller_path(mut self, path: &str) -> Self {
        if let Some(source) = &mut self.unit.caller_source {
            source.path = Some(path.into());
        }
        self
    }
}

impl CallerSource {
    /// For a nested collection initializer the binder has the extent of
    /// `Name = { ... }`. Only the name supplies the receiver. A creation
    /// already carries the span of the type or the target-typed expression.
    #[must_use]
    pub fn initializer_receiver(&self, target: Span) -> Span {
        let names = &self.file.initialized_members;
        match names.binary_search_by_key(&target.start, |span| span.start) {
            Ok(index) => names[index],
            Err(_) => target,
        }
    }

    /// Returns the original text when the span belongs to this source file.
    #[must_use]
    pub fn text(&self, span: Span) -> Option<&str> {
        self.file.text.get(span.start as usize..span.end as usize)
    }

    /// For calls that span lines, use the opening parenthesis or bracket
    /// (ECMA-334 5th ed 22.5.5.2, The CallerLineNumber attribute).
    #[must_use]
    pub fn call_position(&self, call: Span) -> Option<u32> {
        let pairs = &self.file.argument_lists;
        let index = pairs
            .binary_search_by_key(&call.end, |pair| pair.end)
            .ok()?;
        let open = pairs[index].start;
        (open >= call.start).then_some(open)
    }

    /// A mapping starts on the line after its directive. The lexer keeps
    /// the effective file name until a new one or a reset (ECMA-334 5th ed
    /// 7.5.8, Line directives).
    #[must_use]
    pub fn location(&self, position: u32) -> Option<(i32, Option<&str>)> {
        if position as usize >= self.file.text.len() {
            return None;
        }
        let physical = |at| self.file.starts.partition_point(|&start| start <= at);
        let line = physical(position);
        let path = self.path.as_deref();
        let mappings = &self.file.directives;
        let count =
            mappings.partition_point(|mapping| mapping.position < self.file.starts[line - 1]);
        if let Some(mapping) = mappings[..count].last()
            && let Some(number) = mapping.line
        {
            let first = self.text(number)?.parse::<i32>().ok()?;
            let offset = line - physical(mapping.position) - 1;
            let name = mapping.file.and_then(|span| self.text(span)).or(path);
            return Some((first.checked_add(i32::try_from(offset).ok()?)?, name));
        }
        Some((i32::try_from(line).ok()?, path))
    }
}
