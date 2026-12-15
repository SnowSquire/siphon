//! The IRC line parser and tag decoding: pure functions over one text frame,
//! unit-tested with recorded lines. Nothing here knows about sockets or app
//! state; `chat.rs` interprets the commands.
//!
//! Format per line: `@tags :prefix COMMAND params :trailing`. Tags take
//! `IRCv3` escaping (`\:` `\;` `\s` `\\` `\r` `\n`). Unknown tags and commands
//! are ignored by the caller, never errors here.

use siphon_shared::riffle::ChatBadge;
use siphon_shared::riffle::ChatColor;

/// One parsed IRC line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrcLine {
    pub tags: Vec<(String, String)>,
    pub prefix: Option<String>,
    pub command: String,
    pub params: Vec<String>,
    pub trailing: Option<String>,
}

impl IrcLine {
    /// The (unescaped) value of one tag.
    #[must_use]
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    /// The nick of the prefix (`alice!alice@alice.tmi.twitch.tv` -> `alice`).
    #[must_use]
    pub fn nick(&self) -> Option<&str> {
        self.prefix
            .as_deref()
            .map(|prefix| prefix.split('!').next().unwrap_or(prefix))
    }
}

/// Splits one text frame into lines. Twitch brackets each line with CRLF; a
/// bare LF is tolerated because mocks and proxies are loose about it.
pub fn split_frames(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.trim().is_empty())
}

/// Undo `IRCv3` tag escaping.
fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(':'),
            Some(';') => out.push(';'),
            Some('s') => out.push(' '),
            Some('\\') | None => out.push('\\'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => {
                out.push(other);
            }
        }
    }
    out
}

/// Parses one line. `None` only for a line with no command at all.
#[must_use]
pub fn parse_line(line: &str) -> Option<IrcLine> {
    let (tags, rest) = if let Some(after) = line.strip_prefix('@') {
        let (head, rest) = after.split_once(' ')?;
        let tags = head
            .split(';')
            .filter_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                Some((key.to_owned(), unescape(value)))
            })
            .collect();
        (tags, rest.trim_start())
    } else {
        (Vec::new(), line)
    };
    let (prefix, rest) = if let Some(after) = rest.strip_prefix(':') {
        let (head, rest) = after.split_once(' ')?;
        (Some(head.to_owned()), rest.trim_start())
    } else {
        (None, rest)
    };
    let (command, params, trailing) = match rest.split_once(' ') {
        Some((command, tail)) => {
            let mut params = Vec::new();
            let mut trailing = None;
            let mut rest = tail;
            while !rest.is_empty() {
                if let Some(text) = rest.strip_prefix(':') {
                    trailing = Some(text.to_owned());
                    break;
                }
                if let Some((token, after)) = rest.split_once(' ') {
                    if !token.is_empty() {
                        params.push(token.to_owned());
                    }
                    rest = after.trim_start();
                } else {
                    params.push(rest.to_owned());
                    break;
                }
            }
            (command.to_owned(), params, trailing)
        }
        None => (rest.to_owned(), Vec::new(), None),
    };
    if command.is_empty() {
        return None;
    }
    Some(IrcLine {
        tags,
        prefix,
        command,
        params,
        trailing,
    })
}

/// Parses the `badges` tag: `subscriber/12,moderator/1`. A pair without a
/// version keeps an empty version; anything malformed is skipped.
#[must_use]
pub fn parse_badges(tag: &str) -> Vec<ChatBadge> {
    tag.split(',')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('/') {
            Some((set, version)) => ChatBadge {
                set: set.to_owned(),
                version: version.to_owned(),
            },
            None => ChatBadge {
                set: pair.to_owned(),
                version: String::new(),
            },
        })
        .collect()
}

/// Parses a `#RRGGBB` chat color into the packed form the protocol carries.
#[must_use]
pub fn parse_color(tag: &str) -> Option<ChatColor> {
    let hex = tag.trim().strip_prefix('#')?;
    u32::from_str_radix(hex, 16).ok().map(ChatColor::Twitch)
}

/// One Twitch emote occurrence: the emote's id and its range in UTF-16 code
/// units (the indexing Twitch's own web client slices with — astral
/// characters count two). Converted to byte ranges against the text by
/// [`utf16_range`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwitchEmote {
    pub id: String,
    pub start: usize,
    pub end: usize,
}

/// Parses the `emotes` tag: `25:0-4,1902:7-12/303:14-18`.
#[must_use]
pub fn parse_emotes(tag: &str) -> Vec<TwitchEmote> {
    let mut out = Vec::new();
    for group in tag.split('/') {
        let Some((id, ranges)) = group.split_once(':') else {
            continue;
        };
        for range in ranges.split(',') {
            let Some((start, end)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end)) = (start.parse::<usize>(), end.parse::<usize>()) else {
                continue;
            };
            out.push(TwitchEmote {
                id: id.to_owned(),
                start,
                end,
            });
        }
    }
    out
}

/// The byte range a UTF-16 code-unit range names in `text`, or `None` when
/// it falls outside (or splits a character, which Twitch never sends).
#[must_use]
pub fn utf16_range(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    let mut units = 0usize;
    let mut from = None;
    for (index, c) in text.char_indices() {
        if units == start {
            from = Some(index);
        }
        if units > end {
            break;
        }
        units += c.len_utf16();
        if units == end + 1 {
            return from.map(|first| (first, index + c.len_utf8()));
        }
        if units > end + 1 {
            return None;
        }
    }
    if units == end + 1 {
        from.map(|first| (first, text.len()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_privmsg_line() {
        let line = parse_line(
            "@badges=subscriber/12,moderator/1;color=#FF0000;display-name=Alice;id=abc-123;emotes=25:6-10 \
             :alice!alice@alice.tmi.twitch.tv PRIVMSG #pokimane :hello Kappa world",
        )
        .expect("line");
        assert_eq!(line.tag("id"), Some("abc-123"));
        assert_eq!(line.nick(), Some("alice"));
        assert_eq!(line.command, "PRIVMSG");
        assert_eq!(line.params, ["#pokimane"]);
        assert_eq!(line.trailing.as_deref(), Some("hello Kappa world"));
        assert_eq!(
            parse_badges(line.tag("badges").expect("badges")),
            [
                ChatBadge {
                    set: "subscriber".to_owned(),
                    version: "12".to_owned()
                },
                ChatBadge {
                    set: "moderator".to_owned(),
                    version: "1".to_owned()
                },
            ]
        );
        assert_eq!(
            parse_color(line.tag("color").expect("color")),
            Some(ChatColor::Twitch(0xFF_0000))
        );
    }

    #[test]
    fn tags_unescape_per_ircv3() {
        let line = parse_line("@system-msg=alice\\ssubscribed\\:thanks\\s\\n PRIVMSG #x :hi")
            .expect("line");
        assert_eq!(line.tag("system-msg"), Some("alice subscribed:thanks \n"));
    }

    #[test]
    fn a_reply_line_reads_both_levels() {
        let line = parse_line(
            "@reply-parent-msg-id=parent-1;reply-parent-display-name=Bob;\
             reply-thread-parent-msg-id=root-1;id=child-1 \
             :carol!carol@carol.tmi.twitch.tv PRIVMSG #room :@Bob hi",
        )
        .expect("line");
        assert_eq!(line.tag("reply-parent-msg-id"), Some("parent-1"));
        assert_eq!(line.tag("reply-thread-parent-msg-id"), Some("root-1"));
        assert_eq!(line.trailing.as_deref(), Some("@Bob hi"));
    }

    #[test]
    fn ping_and_numerics_parse_without_tags() {
        let ping = parse_line("PING :tmi.twitch.tv").expect("ping");
        assert_eq!(ping.command, "PING");
        assert_eq!(ping.trailing.as_deref(), Some("tmi.twitch.tv"));
        let welcome = parse_line(":tmi.twitch.tv 001 alice :Welcome, GLHF!").expect("welcome");
        assert_eq!(welcome.command, "001");
        assert_eq!(welcome.params, ["alice"]);
    }

    #[test]
    fn emote_ranges_count_utf16_units() {
        // An astral emoji is one scalar but two UTF-16 units: the range
        // after it must still land on the emote, which is the indexing
        // Twitch's web client slices with.
        let text = "😀 Kappa!";
        assert_eq!(utf16_range(text, 3, 7), Some((5, text.len() - 1)));
        assert_eq!(&text[5..text.len() - 1], "Kappa");
        assert_eq!(
            parse_emotes("25:3-7"),
            [TwitchEmote {
                id: "25".to_owned(),
                start: 3,
                end: 7
            }]
        );
        assert_eq!(utf16_range(text, 3, 99), None);
    }

    #[test]
    fn frames_split_on_crlf_and_bare_lf() {
        let frames: Vec<&str> = split_frames("PING :a\r\nPING :b\n\nPING :c\r\n").collect();
        assert_eq!(frames, ["PING :a", "PING :b", "PING :c"]);
    }
}
