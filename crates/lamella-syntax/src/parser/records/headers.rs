//! Recognize nested generic records in versions where a method can still
//! return a type named record (ECMA-334 4th ed 25.6, Generic methods,
//! and C# 9 proposal, Records).

use super::{Keyword, Modifier, Parser, Punctuator, TokenKind};

impl Parser {
    pub(super) fn earlier_generic_record(&self, open: usize, modifiers: &[Modifier]) -> bool {
        use Punctuator::*;
        use TokenKind::Punctuator as P;

        // Skip attributes as a unit so that a comparison in one cannot
        // close the list (ECMA-334 4th ed 25.1.1, Type parameters).
        let mut tokens = self.tokens[open + 1..].iter().map(|token| &token.kind);
        loop {
            match tokens.next() {
                Some(P(GreaterThan)) => break,
                Some(P(OpenBracket)) => {
                    if !through_group(&mut tokens, OpenBracket, CloseBracket) {
                        return false;
                    }
                }
                Some(TokenKind::Identifier(_) | P(Comma)) => {}
                _ => return false,
            }
        }

        match tokens.next() {
            Some(P(OpenBrace | Semicolon | Colon)) => return true,
            Some(TokenKind::Identifier(word)) if &**word == "where" => return true,
            Some(P(OpenParen)) if through_group(&mut tokens, OpenParen, CloseParen) => {}
            // Leave a dot for the member parser (ECMA-334 4th ed 25.3.2,
            // Explicit interface member implementations).
            _ => return false,
        }
        let mut tail = tokens.next();
        if matches!(tail, Some(TokenKind::Identifier(word)) if &**word == "where") {
            tail =
                tokens.find(|kind| matches!(kind, P(OpenBrace | CloseBrace | Semicolon | EqualsGreaterThan)));
        }
        match tail {
            Some(P(Colon)) => true,
            Some(P(OpenBrace)) => match tokens.next() {
                // An empty block cannot return a value. In an async method
                // the name could denote Task (ECMA-334 2nd ed 17.5.8, Method
                // body, and ECMA-334 5th ed 15.6.11, Method body).
                Some(P(CloseBrace)) => !modifiers.contains(&Modifier::Async),
                Some(TokenKind::Keyword(
                    Keyword::Public
                    | Keyword::Private
                    | Keyword::Protected
                    | Keyword::Internal
                    | Keyword::Class
                    | Keyword::Struct
                    | Keyword::Interface
                    | Keyword::Enum,
                )) => true,
                _ => modifiers.contains(&Modifier::Sealed) && !modifiers.contains(&Modifier::Override),
            },
            // An abstract or external method can end here, as can an
            // interface method (ECMA-334 2nd ed 17.5.8, Method body,
            // and 20.2.1, Interface methods).
            Some(P(Semicolon)) => {
                !modifiers.contains(&Modifier::Abstract)
                    && !modifiers.contains(&Modifier::Extern)
                    && !self.interface_member_here()
            }
            _ => false,
        }
    }

    // Only the ambiguous semicolon needs the enclosing type's kind.
    // Skip completed bodies, then match the name to avoid mistaking a
    // class or struct constraint for the declaration.
    fn interface_member_here(&self) -> bool {
        let mut depth = 0usize;
        let mut before = self.tokens[..=self.position].windows(2).rev();
        for pair in &mut before {
            match pair[0].kind {
                TokenKind::Punctuator(Punctuator::CloseBrace) => depth += 1,
                TokenKind::Punctuator(Punctuator::OpenBrace) if depth == 0 => break,
                TokenKind::Punctuator(Punctuator::OpenBrace) => depth -= 1,
                _ => {}
            }
        }
        for pair in before {
            if matches!(&pair[1].kind, TokenKind::Identifier(name) if Some(name) == self.enclosing.last()) {
                match pair[0].kind {
                    TokenKind::Keyword(Keyword::Interface) => return true,
                    TokenKind::Keyword(Keyword::Class | Keyword::Struct) => return false,
                    _ => {}
                }
            }
        }
        false
    }
}

fn through_group<'a>(
    tokens: &mut impl Iterator<Item = &'a TokenKind>,
    open: Punctuator,
    close: Punctuator,
) -> bool {
    let mut depth = 1usize;
    for token in tokens {
        if let TokenKind::Punctuator(p) = token {
            if *p == open {
                depth += 1;
            } else if *p == close {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
        }
    }
    false
}
