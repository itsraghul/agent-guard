//! Adds entries to a JSON text without rewriting the rest of it.
//!
//! A settings file belongs to its owner: the order of its keys, its indentation and its line
//! endings should survive an edit. Parsing it and printing it again would lose those, so this
//! finds the place in the text and inserts there. It only knows enough JSON to find places;
//! the caller has already had `serde_json` accept the text, and has it judge the result.

/// Where an object or array is in the text.
#[derive(Clone, Copy, Debug)]
struct Container {
    /// Just after the opening bracket.
    start: usize,
    /// At the closing bracket.
    end: usize,
    /// Just after the last member, if there is one.
    last: Option<usize>,
}

/// Adds `item` as the last member of the object or array that `path` leads to from the root.
/// `item` is one line of JSON, with its key if it goes into an object. `None` when there is no
/// object or array at `path`.
pub fn append(text: &str, path: &[&str], item: &str) -> Option<String> {
    let at = find(text, path)?;
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let unit = indent_unit(text);
    let inner = unit.repeat(path.len() + 1);
    let mut out = String::with_capacity(text.len() + item.len() + 16);
    match at.last {
        Some(last) => {
            out.push_str(&text[..last]);
            out.push_str(&format!(",{nl}{inner}{item}"));
            out.push_str(&text[last..]);
        }
        None => {
            out.push_str(&text[..at.start]);
            out.push_str(&format!("{nl}{inner}{item}{nl}{}", unit.repeat(path.len())));
            out.push_str(&text[at.end..]);
        }
    }
    Some(out)
}

/// What the first key of the file is indented with; two spaces when it is not on its own line.
fn indent_unit(text: &str) -> String {
    let rest = text.trim_start().strip_prefix('{').unwrap_or_default();
    let blank = &rest[..rest.len() - rest.trim_start().len()];
    match blank.rsplit_once('\n') {
        Some((_, indent)) if !indent.is_empty() && !rest.trim_start().starts_with('}') => {
            indent.to_string()
        }
        _ => "  ".to_string(),
    }
}

fn find(text: &str, path: &[&str]) -> Option<Container> {
    let mut scan = Scan {
        bytes: text.as_bytes(),
        at: 0,
    };
    scan.blank();
    let mut here = scan.at;
    for key in path {
        here = member(text, here, key)?;
    }
    scan.at = here;
    scan.container(|_, _| {})
}

/// Where the value of `key` starts in the object at `at`. With the key there twice it is the
/// last one, as for every common JSON reader.
fn member(text: &str, at: usize, key: &str) -> Option<usize> {
    let mut scan = Scan {
        bytes: text.as_bytes(),
        at,
    };
    if scan.peek()? != b'{' {
        return None;
    }
    let mut found = None;
    scan.container(|name, value| {
        let name = name.and_then(|(from, to)| serde_json::from_str::<String>(&text[from..to]).ok());
        if name.as_deref() == Some(key) {
            found = Some(value);
        }
    })?;
    found
}

struct Scan<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Scan<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn blank(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    /// Reads the object or array here, calling `each` with the place of every member's key (in
    /// an object) and the start of its value.
    fn container(
        &mut self,
        mut each: impl FnMut(Option<(usize, usize)>, usize),
    ) -> Option<Container> {
        let close = match self.peek()? {
            b'{' => b'}',
            b'[' => b']',
            _ => return None,
        };
        self.at += 1;
        let start = self.at;
        let mut last = None;
        loop {
            self.blank();
            if self.peek()? == close {
                let end = self.at;
                self.at += 1;
                return Some(Container { start, end, last });
            }
            if self.peek()? == b',' {
                self.at += 1;
                self.blank();
            }
            let name = if close == b'}' {
                let from = self.at;
                self.string()?;
                let to = self.at;
                self.blank();
                if self.peek()? != b':' {
                    return None;
                }
                self.at += 1;
                self.blank();
                Some((from, to))
            } else {
                None
            };
            each(name, self.at);
            self.value()?;
            last = Some(self.at);
        }
    }

    fn value(&mut self) -> Option<()> {
        match self.peek()? {
            b'{' | b'[' => self.container(|_, _| {}).map(|_| ()),
            b'"' => self.string(),
            _ => {
                let from = self.at;
                while self
                    .peek()
                    .is_some_and(|b| !b.is_ascii_whitespace() && !b",]}".contains(&b))
                {
                    self.at += 1;
                }
                (self.at > from).then_some(())
            }
        }
    }

    fn string(&mut self) -> Option<()> {
        if self.peek()? != b'"' {
            return None;
        }
        self.at += 1;
        loop {
            match self.peek()? {
                b'"' => {
                    self.at += 1;
                    return Some(());
                }
                b'\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_adds_after_the_last_member_and_keeps_the_rest() {
        let text = "{\n    \"z\": 1,\n    \"a\": [ 1,2 ]\n}\n";
        assert_eq!(
            append(text, &[], "\"new\": true").unwrap(),
            "{\n    \"z\": 1,\n    \"a\": [ 1,2 ],\n    \"new\": true\n}\n"
        );
        assert_eq!(
            append(text, &["a"], "3").unwrap(),
            "{\n    \"z\": 1,\n    \"a\": [ 1,2,\n        3 ]\n}\n"
        );
    }

    #[test]
    fn empty_containers_are_opened_up() {
        assert_eq!(append("{}", &[], "\"a\": 1").unwrap(), "{\n  \"a\": 1\n}");
        assert_eq!(
            append("{\n\t\"h\": { }\n}", &["h"], "\"a\": 1").unwrap(),
            "{\n\t\"h\": {\n\t\t\"a\": 1\n\t}\n}"
        );
    }

    #[test]
    fn brackets_and_keys_inside_strings_do_not_mislead_it() {
        let text = r#"{"x": "}\"],{ \"h\": [", "\\": {"h": 1}, "h": ["]"], "y": -1.5e3}"#;
        let out = append(text, &["h"], "2").unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value["h"], serde_json::json!(["]", 2]));
        assert_eq!(value["\\"], serde_json::json!({"h": 1}));
        assert!(out.ends_with(", \"y\": -1.5e3}"));
    }

    #[test]
    fn an_escaped_key_is_the_same_key() {
        let out = append(r#"{"\u0068ooks": []}"#, &["hooks"], "1").unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value, serde_json::json!({"hooks": [1]}));
    }

    #[test]
    fn of_two_equal_keys_the_last_one_counts() {
        let out = append(r#"{"h": [1], "h": [2]}"#, &["h"], "3").unwrap();
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(value, serde_json::json!({"h": [2, 3]}));
        assert!(out.starts_with(r#"{"h": [1], "#));
    }

    #[test]
    fn windows_line_endings_stay() {
        let out = append("{\r\n  \"a\": 1\r\n}\r\n", &[], "\"b\": 2").unwrap();
        assert_eq!(out, "{\r\n  \"a\": 1,\r\n  \"b\": 2\r\n}\r\n");
    }

    #[test]
    fn what_is_not_there_is_not_found() {
        assert!(append("{\"a\": 1}", &["a"], "1").is_none());
        assert!(append("{\"a\": []}", &["b"], "1").is_none());
        assert!(append("[1]", &["a"], "1").is_none());
        for broken in ["", "{", "{\"a\"", "{\"a\":", "{\"a\": \"x", "{\"a\": \"\\"] {
            assert!(append(broken, &["a"], "1").is_none(), "{broken}");
        }
    }
}
