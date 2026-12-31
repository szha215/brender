use std::collections::BTreeSet;

const MAX_XML_BYTES: usize = 16 * 1024 * 1024;
const MAX_XML_DEPTH: usize = 64;
const MAX_XML_NODES: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XmlNode {
    pub name: String,
    pub text: String,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    #[must_use]
    pub fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|node| node.name == name)
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> {
        self.children.iter().filter(move |node| node.name == name)
    }

    #[must_use]
    pub fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name).map(|node| node.text.as_str())
    }
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    nodes: usize,
}

pub fn parse(input: &str) -> Result<XmlNode, &'static str> {
    if input.len() > MAX_XML_BYTES {
        return Err("XML document exceeds maximum size");
    }
    let mut parser = Parser {
        input,
        pos: 0,
        nodes: 0,
    };
    parser.skip_prolog()?;
    let root = parser.parse_element(0)?;
    parser.skip_prolog()?;
    if parser.pos != parser.input.len() {
        return Err("unexpected trailing XML content");
    }
    Ok(root)
}

pub fn parse_bytes(input: &[u8]) -> Result<XmlNode, &'static str> {
    let text = std::str::from_utf8(input).map_err(|_| "invalid UTF-8 XML")?;
    parse(text)
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        self.input.get(self.pos..).unwrap_or("")
    }

    fn skip_ws(&mut self) -> usize {
        let start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if is_xml_ws(ch) {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        self.pos - start
    }

    fn skip_prolog(&mut self) -> Result<(), &'static str> {
        loop {
            let _ = self.skip_ws();
            if self.rest().starts_with("<?") {
                let end = self.rest().find("?>").ok_or("unterminated XML PI")?;
                self.pos += end + 2;
            } else if self.rest().starts_with("<!--") {
                let end = self.rest().find("-->").ok_or("unterminated XML comment")?;
                self.pos += end + 3;
            } else if self.rest().starts_with("<!DOCTYPE") {
                let end = self.rest().find('>').ok_or("unterminated XML doctype")?;
                self.pos += end + 1;
            } else {
                return Ok(());
            }
        }
    }

    fn parse_element(&mut self, depth: usize) -> Result<XmlNode, &'static str> {
        if depth >= MAX_XML_DEPTH {
            return Err("XML nesting depth exceeded");
        }
        self.nodes += 1;
        if self.nodes > MAX_XML_NODES {
            return Err("XML node count exceeded");
        }
        if !self.rest().starts_with('<') {
            return Err("expected XML opening tag");
        }
        self.pos += 1;
        let raw_name = self.read_name()?;
        let self_closing = self.skip_attributes()?;
        let local_name = strip_prefix(raw_name).to_owned();
        if self_closing {
            return Ok(XmlNode {
                name: local_name,
                text: String::new(),
                children: Vec::new(),
            });
        }
        let mut text = String::new();
        let mut children = Vec::new();
        self.parse_children(depth, raw_name, &mut text, &mut children)?;
        Ok(XmlNode {
            name: local_name,
            text,
            children,
        })
    }

    fn parse_children(
        &mut self,
        depth: usize,
        expected_raw_name: &str,
        text: &mut String,
        children: &mut Vec<XmlNode>,
    ) -> Result<(), &'static str> {
        loop {
            if self.rest().is_empty() {
                return Err("unterminated XML element");
            }
            if self.rest().starts_with("</") {
                self.pos += 2;
                let close_raw = self.read_name()?;
                let _ = self.skip_ws();
                if !self.rest().starts_with('>') {
                    return Err("expected '>' in closing XML tag");
                }
                self.pos += 1;
                if close_raw != expected_raw_name {
                    return Err("mismatched XML closing tag");
                }
                return Ok(());
            }
            if self.rest().starts_with("<!--") {
                let end = self.rest().find("-->").ok_or("unterminated XML comment")?;
                self.pos += end + 3;
            } else if self.rest().starts_with("<![CDATA[") {
                self.pos += 9;
                let end = self.rest().find("]]>").ok_or("unterminated XML CDATA")?;
                text.push_str(self.rest().get(..end).ok_or("invalid CDATA slice")?);
                self.pos += end + 3;
            } else if self.rest().starts_with("<?") {
                let end = self.rest().find("?>").ok_or("unterminated XML PI")?;
                self.pos += end + 2;
            } else if self.rest().starts_with('<') {
                children.push(self.parse_element(depth + 1)?);
            } else {
                let next_tag = self.rest().find('<').ok_or("unterminated XML text")?;
                let raw = self.rest().get(..next_tag).ok_or("invalid text slice")?;
                unescape_into(raw, text)?;
                self.pos += next_tag;
            }
        }
    }

    fn read_name(&mut self) -> Result<&'a str, &'static str> {
        let start = self.pos;
        let first = self.rest().chars().next().ok_or("expected XML name")?;
        if !is_name_start_char(first) {
            return Err("invalid XML name start");
        }
        self.pos += first.len_utf8();
        while let Some(ch) = self.rest().chars().next() {
            if is_name_char(ch) {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        self.input.get(start..self.pos).ok_or("invalid name slice")
    }

    fn skip_attributes(&mut self) -> Result<bool, &'static str> {
        let mut seen = BTreeSet::new();
        loop {
            let ws = self.skip_ws();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(true);
            }
            if self.rest().starts_with('>') {
                self.pos += 1;
                return Ok(false);
            }
            if ws == 0 {
                return Err("expected whitespace before XML attribute");
            }
            let attr_name = self.read_name()?;
            if !seen.insert(attr_name) {
                return Err("duplicate XML attribute");
            }
            let _ = self.skip_ws();
            if !self.rest().starts_with('=') {
                return Err("expected '=' in XML attribute");
            }
            self.pos += 1;
            let _ = self.skip_ws();
            self.skip_attribute_value()?;
        }
    }

    fn skip_attribute_value(&mut self) -> Result<(), &'static str> {
        let Some(quote @ ('"' | '\'')) = self.rest().chars().next() else {
            return Err("expected quoted XML attribute value");
        };
        self.pos += quote.len_utf8();
        let value_start = self.pos;
        while let Some(ch) = self.rest().chars().next() {
            if ch == quote {
                let raw = self
                    .input
                    .get(value_start..self.pos)
                    .ok_or("invalid attribute slice")?;
                let mut scratch = String::new();
                unescape_into(raw, &mut scratch)?;
                self.pos += ch.len_utf8();
                return Ok(());
            }
            if ch == '<' {
                return Err("unexpected '<' in XML attribute value");
            }
            self.pos += ch.len_utf8();
        }
        Err("unterminated XML attribute value")
    }
}

fn is_xml_ws(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

fn is_name_start_char(ch: char) -> bool {
    ch.is_ascii_alphabetic() || matches!(ch, '_' | ':')
}

fn is_name_char(ch: char) -> bool {
    is_name_start_char(ch) || ch.is_ascii_digit() || matches!(ch, '-' | '.')
}

fn strip_prefix(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn unescape_into(raw: &str, out: &mut String) -> Result<(), &'static str> {
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).ok_or("invalid entity prefix")?);
        let after = rest.get(amp + 1..).ok_or("unterminated XML entity")?;
        let semi = after.find(';').ok_or("unterminated XML entity")?;
        let entity = after.get(..semi).ok_or("invalid XML entity")?;
        out.push(decode_entity(entity)?);
        rest = after.get(semi + 1..).unwrap_or("");
    }
    out.push_str(rest);
    Ok(())
}

fn decode_entity(entity: &str) -> Result<char, &'static str> {
    match entity {
        "amp" => Ok('&'),
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "quot" => Ok('"'),
        "apos" => Ok('\''),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            let hex = entity.get(2..).ok_or("invalid hex entity")?;
            let code = u32::from_str_radix(hex, 16).map_err(|_| "invalid hex entity")?;
            decode_xml_char(code)
        }
        _ if entity.starts_with('#') => {
            let dec = entity.get(1..).ok_or("invalid decimal entity")?;
            let code = dec.parse::<u32>().map_err(|_| "invalid decimal entity")?;
            decode_xml_char(code)
        }
        _ => Err("unknown XML entity"),
    }
}

fn decode_xml_char(code: u32) -> Result<char, &'static str> {
    let valid_xml_1_0 = matches!(
        code,
        0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10_FFFF
    );
    if !valid_xml_1_0 {
        return Err("forbidden XML character reference");
    }
    char::from_u32(code).ok_or("invalid XML unicode scalar")
}
