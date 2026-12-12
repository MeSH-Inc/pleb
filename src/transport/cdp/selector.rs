//! Lightweight CSS selector list syntax validator for `--wait-for-selector` pre-flight checks.
//!
//! Rejects malformed CSS selectors before opening a CDP WebSocket while allowing standard
//! CSS3/CSS4 selectors (including `:has()`, attribute matchers, namespaces, escapes, and
//! combinators) that Blink executes via `document.querySelector`.

const MAX_NESTING_DEPTH: usize = 16;

pub(crate) fn is_valid_css_selector(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b == 0 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')))
    {
        return false;
    }
    let mut parser = Parser {
        bytes: trimmed.as_bytes(),
        pos: 0,
    };
    parser.parse_selector_list(false, 0) && parser.at_end()
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0C) {
                self.pos += 1;
            } else {
                break;
            }
        }
        self.pos > start
    }

    fn parse_selector_list(&mut self, allow_relative: bool, depth: usize) -> bool {
        if depth > MAX_NESTING_DEPTH {
            return false;
        }
        self.skip_ws();
        if !self.parse_complex_selector(allow_relative, depth) {
            return false;
        }
        loop {
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.pos += 1;
                self.skip_ws();
                if !self.parse_complex_selector(allow_relative, depth) {
                    return false;
                }
            } else {
                break;
            }
        }
        true
    }

    fn parse_complex_selector(&mut self, allow_relative: bool, depth: usize) -> bool {
        self.skip_ws();
        if allow_relative && matches!(self.peek(), Some(b'>' | b'+' | b'~')) {
            self.pos += 1;
            self.skip_ws();
        }
        if !self.parse_compound_selector(depth) {
            return false;
        }
        loop {
            let had_ws = self.skip_ws();
            match self.peek() {
                None | Some(b',' | b')') => return true,
                Some(b'>' | b'+' | b'~') => {
                    self.pos += 1;
                    self.skip_ws();
                    if !self.parse_compound_selector(depth) {
                        return false;
                    }
                }
                Some(_) if had_ws => {
                    if !self.parse_compound_selector(depth) {
                        return false;
                    }
                }
                Some(_) => return false,
            }
        }
    }

    fn parse_compound_selector(&mut self, depth: usize) -> bool {
        let mut matched_any = false;

        // Optional type selector (`tag`, `*`, `ns|tag`, `*|tag`, `|tag`).
        if self.try_parse_type_selector() {
            matched_any = true;
        }

        // Zero or more subclass / pseudo selectors (`#id`, `.class`, `[attr...]`, `:pseudo`, `::pseudo`).
        while let Some(b) = self.peek() {
            match b {
                b'#' | b'.' => {
                    self.pos += 1;
                    if !self.parse_ident() {
                        return false;
                    }
                    matched_any = true;
                }
                b'[' => {
                    if !self.parse_attr_selector() {
                        return false;
                    }
                    matched_any = true;
                }
                b':' => {
                    if !self.parse_pseudo_selector(depth) {
                        return false;
                    }
                    matched_any = true;
                }
                _ => break,
            }
        }

        matched_any
    }

    fn try_parse_type_selector(&mut self) -> bool {
        let save = self.pos;
        match self.peek() {
            Some(b'*') => {
                self.pos += 1;
                if self.peek() == Some(b'|') {
                    self.pos += 1;
                    if !self.parse_star_or_ident() {
                        self.pos = save;
                        return false;
                    }
                }
                true
            }
            Some(b'|') => {
                self.pos += 1;
                if self.parse_star_or_ident() {
                    true
                } else {
                    self.pos = save;
                    false
                }
            }
            Some(_) if self.parse_ident() => {
                if self.peek() == Some(b'|') {
                    self.pos += 1;
                    if !self.parse_star_or_ident() {
                        self.pos = save;
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn parse_star_or_ident(&mut self) -> bool {
        if self.peek() == Some(b'*') {
            self.pos += 1;
            true
        } else {
            self.parse_ident()
        }
    }

    fn parse_attr_selector(&mut self) -> bool {
        if self.peek() != Some(b'[') {
            return false;
        }
        self.pos += 1;
        self.skip_ws();
        // Attribute name (optional `ns|` prefix).
        if self.peek() == Some(b'*') {
            self.pos += 1;
            if self.peek() != Some(b'|') {
                return false;
            }
            self.pos += 1;
            if !self.parse_ident() {
                return false;
            }
        } else if self.peek() == Some(b'|') {
            self.pos += 1;
            if !self.parse_ident() {
                return false;
            }
        } else {
            if !self.parse_ident() {
                return false;
            }
            if self.peek() == Some(b'|') && self.bytes.get(self.pos + 1) != Some(&b'=') {
                self.pos += 1;
                if !self.parse_ident() {
                    return false;
                }
            }
        }

        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return true;
        }

        // Matcher operator: `=`, `~=`, `|=`, `^=`, `$=`, `*=`.
        match self.peek() {
            Some(b'=') => self.pos += 1,
            Some(b'~' | b'|' | b'^' | b'$' | b'*') => {
                self.pos += 1;
                if self.peek() != Some(b'=') {
                    return false;
                }
                self.pos += 1;
            }
            _ => return false,
        }

        self.skip_ws();
        // Value: quoted string or CSS ident.
        match self.peek() {
            Some(b'"' | b'\'') => {
                if !self.parse_string() {
                    return false;
                }
            }
            Some(_) => {
                if !self.parse_ident() {
                    return false;
                }
            }
            None => return false,
        }

        self.skip_ws();
        // Optional case-sensitivity flag (`i`, `I`, `s`, `S`).
        if matches!(self.peek(), Some(b'i' | b'I' | b's' | b'S'))
            && self
                .bytes
                .get(self.pos + 1)
                .is_some_and(|&next| matches!(next, b']' | b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.pos += 1;
            self.skip_ws();
        }

        if self.peek() == Some(b']') {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_pseudo_selector(&mut self, depth: usize) -> bool {
        if self.peek() != Some(b':') {
            return false;
        }
        self.pos += 1;
        let is_element = if self.peek() == Some(b':') {
            self.pos += 1;
            true
        } else {
            false
        };
        let ident_start = self.pos;
        if !self.parse_ident() {
            return false;
        }
        let ident = std::str::from_utf8(&self.bytes[ident_start..self.pos]).unwrap_or("");
        if self.peek() != Some(b'(') {
            return true;
        }
        self.pos += 1;
        if !is_element
            && (ident.eq_ignore_ascii_case("is")
                || ident.eq_ignore_ascii_case("where")
                || ident.eq_ignore_ascii_case("not")
                || ident.eq_ignore_ascii_case("has"))
        {
            let allow_rel = ident.eq_ignore_ascii_case("has");
            if !self.parse_selector_list(allow_rel, depth + 1) {
                return false;
            }
            self.skip_ws();
            if self.peek() == Some(b')') {
                self.pos += 1;
                return true;
            }
            return false;
        }

        // Generic balanced functional pseudo argument (`:nth-child(2n+1)`, `:lang(en)`, etc.).
        self.skip_ws();
        if self.peek() == Some(b')') {
            return false;
        }
        let mut paren_depth = 1usize;
        while let Some(b) = self.peek() {
            match b {
                b'"' | b'\'' => {
                    if !self.parse_string() {
                        return false;
                    }
                }
                b'\\' => {
                    if !self.parse_escape() {
                        return false;
                    }
                }
                b'(' => {
                    paren_depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    paren_depth -= 1;
                    self.pos += 1;
                    if paren_depth == 0 {
                        return true;
                    }
                }
                _ => self.pos += 1,
            }
        }
        false
    }

    fn parse_string(&mut self) -> bool {
        let Some(quote) = self.peek() else {
            return false;
        };
        if !matches!(quote, b'"' | b'\'') {
            return false;
        }
        self.pos += 1;
        while let Some(b) = self.peek() {
            if b == quote {
                self.pos += 1;
                return true;
            }
            if b == b'\n' || b == b'\r' {
                return false;
            }
            if b == b'\\' {
                if !self.parse_escape() {
                    return false;
                }
            } else {
                self.pos += 1;
            }
        }
        false
    }

    fn parse_escape(&mut self) -> bool {
        if self.peek() != Some(b'\\') {
            return false;
        }
        self.pos += 1;
        let Some(b) = self.peek() else {
            return false;
        };
        if b == b'\n' || b == b'\r' {
            return false;
        }
        if b.is_ascii_hexdigit() {
            let mut hex_count = 0;
            while hex_count < 6 && self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                self.pos += 1;
                hex_count += 1;
            }
            // Optional single trailing whitespace after hex escape.
            if matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.pos += 1;
            }
        } else {
            self.pos += 1;
        }
        true
    }

    fn parse_ident(&mut self) -> bool {
        let start = self.pos;
        let mut had_char = false;

        // Leading `--` custom-ident or single `-` followed by ident-start / escape.
        if self.peek() == Some(b'-') {
            self.pos += 1;
            if self.peek() == Some(b'-') {
                self.pos += 1;
                had_char = true;
            }
        }

        if !had_char {
            match self.peek() {
                Some(b'\\') => {
                    if !self.parse_escape() {
                        self.pos = start;
                        return false;
                    }
                    had_char = true;
                }
                Some(b) if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 => {
                    self.pos += 1;
                    had_char = true;
                }
                _ => {
                    self.pos = start;
                    return false;
                }
            }
        }

        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b >= 0x80 {
                self.pos += 1;
            } else if b == b'\\' {
                if !self.parse_escape() {
                    self.pos = start;
                    return false;
                }
            } else {
                break;
            }
        }
        had_char
    }
}

#[cfg(test)]
mod tests {
    use super::is_valid_css_selector;

    #[test]
    fn validates_common_and_modern_css_selectors() {
        for valid in [
            "main",
            ".ready",
            "#app > section.content + div ~ p",
            "[data-testid='tweet']",
            r#"article[data-ready="1"]"#,
            "a[href^=\"https://\" i]",
            "div:nth-child(2n+1):not(.hidden)",
            "main:has(> article.loaded)",
            ".a, .b, [role=main]",
            r".foo\:bar",
        ] {
            assert!(is_valid_css_selector(valid), "expected valid: {valid}");
        }
    }

    #[test]
    fn rejects_malformed_css_selectors() {
        for invalid in [
            "",
            "   ",
            "div[",
            "div[a='unclosed]",
            "div >",
            "> div",
            "div >> span",
            "div,",
            ",div",
            "..foo",
            "##bar",
            "div:",
            "div:not()",
            "div:not(span",
            "div[a==b]",
            "div\0span",
        ] {
            assert!(
                !is_valid_css_selector(invalid),
                "expected invalid: {invalid}"
            );
        }
    }
}
