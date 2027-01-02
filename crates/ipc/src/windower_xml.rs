//! Borrowed Windower settings shared by the autoload editor and game host.
//! Only direct entries are actionable. Unknown elements remain intact.

#[derive(Debug, Clone, Copy)]
pub struct TagSpan {
    pub open_start: usize,
    pub header_end: usize,
    pub inner_end: usize,
    pub close_end: usize,
    pub self_closing: bool,
}

/// Keep the original XML of each entry, including names the launcher cannot
/// manage. Only newly inserted items need generated markup.
pub enum AutoloadNode<'a> {
    Plugin(&'a str, &'a str),
    Addon(&'a str, &'a str),
    Verbatim(&'a str),
}

pub struct Profile<'a> {
    xml: &'a str,
    pub span: TagSpan,
    pub fields: Vec<(&'a str, TagSpan)>,
}

impl<'a> Profile<'a> {
    pub fn name(&self) -> &'a str {
        self.name_range().map_or("", |r| &self.xml[r])
    }

    pub fn value(&self, key: &str) -> Option<&'a str> {
        let (_, field) = self
            .fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))?;
        (!field.self_closing).then(|| self.xml[field.header_end..field.inner_end].trim())
    }

    pub fn name_range(&self) -> Option<std::ops::Range<usize>> {
        let mut rest = &self.xml[self.span.open_start..self.span.header_end];
        while let Some((key, rhs)) = rest.split_once('=') {
            let rhs = rhs.trim_start();
            let Some(quote @ ('\'' | '"')) = rhs.chars().next() else {
                break;
            };
            let Some((value, tail)) = rhs[1..].split_once(quote) else {
                break;
            };
            if key
                .split_ascii_whitespace()
                .next_back()
                .is_some_and(|k| k.eq_ignore_ascii_case("name"))
            {
                let start = self.span.header_end - rhs.len() + 1;
                return Some(start..start + value.len());
            }
            rest = tail;
        }
        None
    }
}

#[derive(Default)]
pub struct Settings<'a> {
    pub span: Option<TagSpan>,
    pub insert_at: usize,
    pub nodes: Vec<AutoloadNode<'a>>,
    pub branch: Option<&'a str>,
    pub duplicate_autoload: bool,
    pub profiles: Vec<Profile<'a>>,
    pub settings_end: usize,
    pub profiles_end: Option<usize>,
}

pub fn parse(xml: &str) -> Result<Settings<'_>, &'static str> {
    const INVALID: &str = "Could not read the Windower settings structure.";
    let mut out = Settings::default();
    let mut profile = None;
    let mut stack: Vec<(&str, usize, usize)> = Vec::new();
    let (mut cur, mut gap) = (0, 0);
    while let Some(offset) = xml[cur..].find('<') {
        let start = cur + offset;
        let rest = &xml[start..];
        if let Some((open, close)) = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")]
            .into_iter()
            .find(|(open, _)| rest.starts_with(open))
        {
            cur = start + open.len() + rest[open.len()..].find(close).ok_or(INVALID)? + close.len();
            continue;
        }
        let mut quote = None;
        let gt = rest
            .bytes()
            .position(|b| {
                if quote == Some(b) {
                    quote = None;
                } else if quote.is_none() && matches!(b, b'"' | b'\'') {
                    quote = Some(b);
                }
                b == b'>' && quote.is_none()
            })
            .ok_or(INVALID)?;
        cur = start + gt + 1;
        let header = rest[1..gt].trim_end();
        if header.contains('<') {
            return Err(INVALID);
        }
        let (tag, sp) = if let Some(close) = header.strip_prefix('/') {
            let (tag, open_start, header_end) = stack.pop().ok_or(INVALID)?;
            if tag != close {
                return Err(INVALID);
            }
            (
                tag,
                TagSpan {
                    open_start,
                    header_end,
                    inner_end: start,
                    close_end: cur,
                    self_closing: false,
                },
            )
        } else {
            let tag = header
                .trim_end_matches('/')
                .split_ascii_whitespace()
                .next()
                .ok_or(INVALID)?;
            if stack.is_empty() {
                if out.insert_at != 0
                    || !tag.eq_ignore_ascii_case("settings")
                    || header.ends_with('/')
                {
                    return Err(INVALID);
                }
                out.insert_at = cur;
            }
            if tag.eq_ignore_ascii_case("profile")
                && (stack.len() == 1
                    || matches!(stack.as_slice(), [_, (p, _, _)] if p.eq_ignore_ascii_case("profiles")))
            {
                profile = Some((start, Vec::new()));
            }
            if !header.ends_with('/') {
                stack.push((tag, start, cur));
                continue;
            }
            (
                tag,
                TagSpan {
                    open_start: start,
                    header_end: cur,
                    inner_end: cur,
                    close_end: cur,
                    self_closing: true,
                },
            )
        };
        if let Some((start, fields)) = &mut profile
            && stack.last().is_some_and(|(_, open, _)| open == start)
        {
            fields.push((tag, sp));
        }
        match stack.as_slice() {
            [] => out.settings_end = sp.inner_end,
            [_] if tag.eq_ignore_ascii_case("profiles") && !sp.self_closing => {
                out.profiles_end.get_or_insert(sp.inner_end);
            }
            [_] if tag.eq_ignore_ascii_case("launcher") => out.insert_at = sp.close_end,
            [_] if tag.eq_ignore_ascii_case("autoload") => {
                if out.span.is_some() {
                    out.duplicate_autoload = true;
                    continue;
                }
                out.span = Some(sp);
                let tail = xml[gap.max(sp.header_end)..sp.inner_end].trim();
                if !tail.is_empty() {
                    out.nodes.push(AutoloadNode::Verbatim(tail));
                }
            }
            [_, (parent, _, header)]
                if out.span.is_none()
                    && parent.eq_ignore_ascii_case("autoload")
                    && (tag.eq_ignore_ascii_case("plugin")
                        || tag.eq_ignore_ascii_case("addon")) =>
            {
                let extra = xml[gap.max(*header)..sp.open_start].trim();
                if !extra.is_empty() {
                    out.nodes.push(AutoloadNode::Verbatim(extra));
                }
                let name = xml[sp.header_end..sp.inner_end].trim();
                let raw = &xml[sp.open_start..sp.close_end];
                out.nodes.push(if name.is_empty() {
                    AutoloadNode::Verbatim(raw)
                } else if tag.eq_ignore_ascii_case("addon") {
                    AutoloadNode::Addon(name, raw)
                } else {
                    AutoloadNode::Plugin(name, raw)
                });
                gap = sp.close_end;
            }
            [_, (parent, _, _)]
                if parent.eq_ignore_ascii_case("launcher")
                    && tag.eq_ignore_ascii_case("branch")
                    && out.branch.is_none() =>
            {
                let value = xml[sp.header_end..sp.inner_end].trim();
                if !value.is_empty() {
                    out.branch = Some(value);
                }
            }
            _ if profile
                .as_ref()
                .is_some_and(|(start, _)| *start == sp.open_start) =>
            {
                if let Some((_, fields)) = profile.take() {
                    out.profiles.push(Profile {
                        xml,
                        span: sp,
                        fields,
                    });
                }
            }
            _ => {}
        }
    }
    if out.insert_at == 0 || !stack.is_empty() {
        return Err(INVALID);
    }
    Ok(out)
}
