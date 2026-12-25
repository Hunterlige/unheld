//! Finds code nested too deeply to parse, which would overflow the stack.

use ruff_python_ast::token::TokenKind;
use ruff_python_parser::{Mode, lexer};

/// Room for any code of `SMALL` bytes, however it nests, and for `LIMIT` levels in more.
pub(crate) const STACK_SIZE: usize = 64 << 20;

/// Bytes too few to nest deeper than the stack has room for.
const SMALL: usize = 50_000;

/// Python gives up on 200 brackets in each other, and on some 20,000 levels of anything else.
const LIMIT: usize = 10_000;

pub(crate) fn is_too_deep(source: &str) -> bool {
    if source.len() <= SMALL {
        return false;
    }
    let mut lexer = lexer::lex(source, Mode::Module);
    // The operators so far in each bracket that is open, every one of which may nest what is before
    // or after it, and how many there are.
    let mut open = vec![0_usize];
    let mut depth = 0_usize;
    loop {
        let last = open.len() - 1;
        match lexer.next_token() {
            TokenKind::EndOfFile => return false,
            TokenKind::Comma | TokenKind::Newline | TokenKind::Semi => {
                depth -= std::mem::take(&mut open[last]);
            }
            TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => {
                // What is called or read from is nested in it too.
                open[last] += 1;
                open.push(1);
                depth += 2;
            }
            TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => {
                if last > 0 {
                    depth -= open.pop().unwrap_or(0);
                }
            }
            TokenKind::Indent => depth += 1,
            TokenKind::Dedent => depth = depth.saturating_sub(1),
            TokenKind::Dot
            | TokenKind::Lambda
            | TokenKind::Await
            | TokenKind::Not
            | TokenKind::Else
            | TokenKind::ColonEqual
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::DoubleStar
            | TokenKind::Slash
            | TokenKind::DoubleSlash
            | TokenKind::Percent
            | TokenKind::At
            | TokenKind::Vbar
            | TokenKind::Amper
            | TokenKind::CircumFlex
            | TokenKind::Tilde
            | TokenKind::LeftShift
            | TokenKind::RightShift => {
                open[last] += 1;
                depth += 1;
            }
            _ => {}
        }
        if depth > LIMIT {
            return true;
        }
    }
}
