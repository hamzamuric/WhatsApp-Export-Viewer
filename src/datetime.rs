//! Recognises the date/time part of a WhatsApp export line in any locale.
//!
//! WhatsApp writes the timestamp in the phone's regional format, so there is
//! no single layout. The variants this module copes with:
//!
//! * **Frame**: iPhone `[date time] sender: text`, Android `date time - sender: text`.
//! * **Date**: three numbers in day-month-year, month-day-year or
//!   year-month-day order, separated by `/ . - ,` or spaces ("15. 08. 2026."),
//!   with 2- or 4-digit years. The order is inferred from the whole file.
//! * **Time**: `15:45`, `15:45:00`, `23.12.35`, `18 h 39`, with or without a
//!   12-hour day-period marker before or after it (`PM`, `p. m.`, `nachm.`,
//!   `下午`, `오후`, `م`, "in the evening", "da noite", …).
//! * **Digits**: Western, Arabic-Indic and Persian.
//! * **Years**: Gregorian, or Thai Buddhist (`BE`, 543 years ahead).
//! * Invisible direction marks and narrow no-break spaces anywhere.

use nom::{
    IResult, Parser,
    branch::alt,
    bytes::complete::{take, take_while1},
    combinator::map,
    multi::many0,
};

// ----------------------------------------------------------------- types ----

/// A point in time as written in the export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

impl Timestamp {
    /// `4 Nov 2025`: the same date reads the same in every locale.
    pub fn date_string(&self) -> String {
        format!("{} {} {}", self.day, MONTHS[(self.month as usize - 1) % 12], self.year)
    }

    /// `22:05`
    pub fn time_string(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    /// Calendar day, for grouping and the date picker.
    pub fn day_key(&self) -> (u32, u32, u32) {
        (self.year, self.month, self.day)
    }

}

/// How the clock part says "before noon" / "after noon".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Period {
    /// Morning-like: 12 → 0.
    Am,
    /// Afternoon-like: 12 stays 12, 1–11 → +12.
    Pm,
    /// "at night": 12 → 0, 1–5 stay, 6–11 → +12.
    Night,
}

/// Numbers of a header, before the date order is known.
#[derive(Debug, Clone)]
pub struct RawStamp {
    date: [u32; 3],
    digits: [u8; 3],
    hour: u32,
    minute: u32,
    second: u32,
    period: Option<Period>,
    buddhist: bool,
}

// --------------------------------------------------------------- helpers ----

/// Value of a Western, Arabic-Indic or Persian digit (`٣` → 3, `۴` → 4).
pub fn digit_value(c: char) -> Option<u32> {
    if let Some(d) = c.to_digit(10) {
        return Some(d);
    }
    // Arabic-Indic (U+0660) and Persian (U+06F0) digits.
    let c = c as u32;
    [0x0660, 0x06F0].iter().find(|&&b| (b..b + 10).contains(&c)).map(|b| c - b)
}

/// Direction marks and other zero-width characters.
pub fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{061c}' | '\u{feff}'
    )
}

fn is_space(c: char) -> bool {
    c.is_whitespace() || is_invisible(c)
}

fn is_dash(c: char) -> bool {
    matches!(c, '-' | '–' | '—' | '‐' | '‑' | '−')
}

// ------------------------------------------------------------- tokenizer ----

#[derive(Debug, Clone, Copy)]
enum Tok<'a> {
    Num { value: u32, digits: usize },
    Word(&'a str),
    Other,
}

fn number(i: &str) -> IResult<&str, Tok<'_>> {
    map(take_while1(|c| digit_value(c).is_some()), |s: &str| Tok::Num {
        value: s
            .chars()
            .filter_map(digit_value)
            .fold(0u32, |acc, d| acc.saturating_mul(10).saturating_add(d)),
        digits: s.chars().count(),
    })
    .parse(i)
}

fn word(i: &str) -> IResult<&str, Tok<'_>> {
    map(take_while1(|c: char| c.is_alphabetic() && digit_value(c).is_none()), Tok::Word).parse(i)
}

fn other(i: &str) -> IResult<&str, Tok<'_>> {
    map(take(1usize), |_| Tok::Other).parse(i)
}

fn tokens(i: &str) -> IResult<&str, Vec<Tok<'_>>> {
    many0(alt((number, word, other))).parse(i)
}

// ------------------------------------------------------------ day period ----

/// Marker words, compared after lower-casing and dropping dots and spaces.
fn classify_period(letters: &str) -> Option<Period> {
    const AM: &[&str] = &[
        "am", "vorm", "vormittag", "vormittags", "上午", "午前", "오전", "ص", "inthemorning",
        "matin", "damanhã", "damadrugada",
    ];
    const PM: &[&str] = &[
        "pm", "nachm", "nachmittag", "nachmittags", "下午", "午後", "오후", "م", "intheafternoon",
        "intheevening", "aprèsmidi", "soir", "datarde",
    ];
    const NIGHT: &[&str] = &["atnight", "danoite"];

    if AM.contains(&letters) {
        Some(Period::Am)
    } else if PM.contains(&letters) {
        Some(Period::Pm)
    } else if NIGHT.contains(&letters) {
        Some(Period::Night)
    } else {
        None
    }
}

// ------------------------------------------------------- header splitting ----

/// Longest stretch of a line that may hold a timestamp.
const MAX_SPAN: usize = 80;

fn parse_span(span: &str) -> Option<RawStamp> {
    let (_, toks) = tokens(span).ok()?;

    let mut nums: Vec<(u32, usize)> = Vec::new();
    let mut letters = String::new();
    let mut buddhist = false;
    for tok in toks {
        match tok {
            Tok::Num { value, digits } => nums.push((value, digits)),
            Tok::Word(w) if w.eq_ignore_ascii_case("be") => buddhist = true,
            Tok::Word(w) => letters.extend(w.chars().flat_map(char::to_lowercase)),
            Tok::Other => {}
        }
    }
    if !(5..=6).contains(&nums.len()) || nums.iter().any(|&(_, d)| d > 4) || letters.chars().count() > 30 {
        return None;
    }

    // Day-period marker. Dates may carry filler like "年月日" or "h"/"Uhr"
    // next to the time; those are not markers.
    let stripped: String = letters.chars().filter(|c| !"年月日".contains(*c)).collect();
    let period = classify_period(&letters).or_else(|| classify_period(&stripped));

    let (hour, minute, second) = match nums.len() {
        5 => (nums[3].0, nums[4].0, 0),
        _ => (nums[3].0, nums[4].0, nums[5].0),
    };
    if hour > 24 || minute > 59 || second > 59 {
        return None;
    }

    Some(RawStamp {
        date: [nums[0].0, nums[1].0, nums[2].0],
        digits: [nums[0].1 as u8, nums[1].1 as u8, nums[2].1 as u8],
        hour,
        minute,
        second,
        period,
        buddhist,
    })
}

/// Splits `line` into its timestamp and the rest (`sender: text`), if the
/// line starts with a WhatsApp header. The rest keeps any leading direction
/// mark, because those mark non-text content.
pub fn split_header(line: &str) -> Option<(RawStamp, &str)> {
    let s = line.trim_start_matches(is_invisible);

    // iPhone: "[span] rest"
    if let Some(inner) = s.strip_prefix('[') {
        let end = inner.char_indices().take(MAX_SPAN).find(|&(_, c)| c == ']')?.0;
        let stamp = parse_span(&inner[..end])?;
        let rest = &inner[end + 1..];
        let rest = rest.strip_prefix(|c: char| c == ' ' || c == '\u{a0}').unwrap_or(rest);
        return Some((stamp, rest));
    }

    // Android: "span - rest" with spaces around the dash.
    let mut prev_space = false;
    for (i, c) in s.char_indices().take(MAX_SPAN) {
        if is_dash(c) && prev_space {
            let after = &s[i + c.len_utf8()..];
            if let Some(rest) = after.strip_prefix(|c: char| c.is_whitespace()) {
                let stamp = parse_span(s[..i].trim_end_matches(is_space))?;
                return Some((stamp, rest));
            }
        }
        prev_space = is_space(c);
    }
    None
}

// ------------------------------------------------------------ resolution ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    Dmy,
    Mdy,
    Ymd,
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        _ => 28,
    }
}

/// How the dates of one file are written. Built once from all headers of
/// the file ([`Resolver::infer`]), then applied to each of them.
pub struct Resolver {
    order: Order,
}

type Key = (u32, u32, u32, u32, u32, u32);

fn inversions(keys: &[Option<Key>]) -> usize {
    let mut last: Option<Key> = None;
    let mut count = 0;
    for key in keys.iter().flatten() {
        if last.is_some_and(|l| *key < l) {
            count += 1;
        }
        last = Some(*key);
    }
    count
}

impl Resolver {
    pub fn infer(raws: &[&RawStamp]) -> Resolver {
        if raws.is_empty() {
            return Resolver { order: Order::Dmy };
        }

        // Year first? Most headers start with a 3+ digit number.
        let first_long = raws.iter().filter(|r| r.digits[0] >= 3).count();
        let order = if first_long * 2 > raws.len() {
            Order::Ymd
        } else {
            // Count the headers that cannot be read in each order. A stray
            // text line that looks like a header must not decide the file.
            let dmy_bad = raws.iter().filter(|r| r.date[1] > 12 || r.date[0] > 31).count();
            let mdy_bad = raws.iter().filter(|r| r.date[0] > 12 || r.date[1] > 31).count();
            if dmy_bad != mdy_bad {
                if dmy_bad < mdy_bad { Order::Dmy } else { Order::Mdy }
            } else {
                // Every date is readable both ways: time runs forwards, so
                // take the reading with fewer jumps back.
                let keys = |order: Order| -> Vec<Option<Key>> {
                    let r = Resolver { order };
                    raws.iter().map(|raw| r.key(raw)).collect()
                };
                let (dmy, mdy) = (inversions(&keys(Order::Dmy)), inversions(&keys(Order::Mdy)));
                if dmy != mdy {
                    if dmy < mdy { Order::Dmy } else { Order::Mdy }
                } else if raws.iter().all(|r| r.period.is_some() && r.digits[2] == 2) {
                    // 2-digit year with AM/PM: the US layout "M/D/YY, h:mm AM".
                    Order::Mdy
                } else {
                    Order::Dmy
                }
            }
        };
        Resolver { order }
    }

    fn key(&self, raw: &RawStamp) -> Option<Key> {
        self.stamp(raw).map(|t| (t.year, t.month, t.day, t.hour, t.minute, t.second))
    }

    /// The timestamp, or `None` if the numbers are not a valid date/time
    /// (then the line is message text, not a header).
    pub fn stamp(&self, raw: &RawStamp) -> Option<Timestamp> {
        let [a, b, c] = raw.date;
        let (year, month, day) = match self.order {
            Order::Dmy => (c, b, a),
            Order::Mdy => (c, a, b),
            Order::Ymd => (a, b, c),
        };

        let year = if raw.buddhist {
            let be = if year < 100 { 2500 + year } else { year };
            be.checked_sub(543)?
        } else if year < 100 {
            if year >= 70 { 1900 + year } else { 2000 + year }
        } else {
            year
        };

        if !(1970..=2200).contains(&year)
            || !(1..=12).contains(&month)
            || day < 1
            || day > days_in_month(year, month)
        {
            return None;
        }

        let hour = self.hour(raw);
        if hour > 23 {
            return None;
        }
        Some(Timestamp { year, month, day, hour, minute: raw.minute, second: raw.second })
    }

    fn hour(&self, raw: &RawStamp) -> u32 {
        let h = raw.hour;
        if !(1..=12).contains(&h) {
            return h; // already a 24-hour value
        }
        match raw.period {
            Some(Period::Am) => h % 12,
            Some(Period::Pm) => h % 12 + 12,
            Some(Period::Night) => match h {
                12 => 0,
                1..=5 => h,
                _ => h + 12,
            },
            None => h,
        }
    }
}

// ----------------------------------------------------------------- tests ----

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses one header on its own (order inferred from just that line).
    fn ts(line: &str) -> (Timestamp, String) {
        let (raw, rest) = split_header(line).unwrap_or_else(|| panic!("no header in {line:?}"));
        let r = Resolver::infer(&[&raw]);
        (r.stamp(&raw).unwrap_or_else(|| panic!("invalid stamp in {line:?}")), rest.to_string())
    }

    fn ymdhm(line: &str) -> (u32, u32, u32, u32, u32) {
        let (t, _) = ts(line);
        (t.year, t.month, t.day, t.hour, t.minute)
    }

    #[test]
    fn digits_of_many_scripts() {
        assert_eq!("٠١٢٣٤٥٦٧٨٩".chars().filter_map(digit_value).collect::<Vec<_>>(), (0..10).collect::<Vec<_>>());
        assert_eq!("۰۱۲۳۴۵۶۷۸۹".chars().filter_map(digit_value).collect::<Vec<_>>(), (0..10).collect::<Vec<_>>());
        assert_eq!(digit_value('x'), None);
    }

    #[test]
    fn iphone_layouts() {
        assert_eq!(ymdhm("[15/01/26, 15:45:00] A: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("[15.01.2026, 15:46:12] A: hi"), (2026, 1, 15, 15, 46));
        assert_eq!(ymdhm("[15-01-2026, 15:45:00] A: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("[14/08/24, 23.12.35] A: hi"), (2024, 8, 14, 23, 12));
        assert_eq!(ymdhm("[2026/01/15, 15:45:00] A: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("[2026. 1. 15. 오후 3:45:00] A: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("[20/8/2025 下午7:27:06] A: hi"), (2025, 8, 20, 19, 27));
        assert_eq!(ymdhm("[20/2/2026، 10:57:14 م] A: hi"), (2026, 2, 20, 22, 57));
        assert_eq!(ymdhm("[\u{200f}20/2/2026، 10:57:14 ص\u{200f}] A: hi"), (2026, 2, 20, 10, 57));
        assert_eq!(ymdhm("[١٧/٤/٢٠٢٦، ١٨:٢٨] A: hi"), (2026, 4, 17, 18, 28));
        assert_eq!(ymdhm("[15/01/26, 3:45:00 p.m.] A: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("[2026-01-15, 3:45:00\u{202f}PM] A: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("\u{200e}[4. 11. 2025., 22:05:43] A: hi"), (2025, 11, 4, 22, 5));
    }

    #[test]
    fn us_layout_is_month_first() {
        // Only 2-digit-year + AM/PM dates that cannot be day-first prove it,
        // so check with a day above 12 and the ambiguous default.
        assert_eq!(ymdhm("[1/15/26, 3:45:00 PM] A: hi").1, 1);
        let (raw, _) = split_header("[1/2/26, 3:45:00 PM] A: hi").unwrap();
        let t = Resolver::infer(&[&raw]).stamp(&raw).unwrap();
        assert_eq!((t.month, t.day), (1, 2)); // M/D/YY with AM/PM
    }

    #[test]
    fn android_layouts() {
        assert_eq!(ymdhm("1/15/26, 3:45\u{202f}PM - Jordan: On my way"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("15/01/2026, 3:45 pm - Ravi: hi"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("12/12/25, 7:30 in the evening - Ravi: Dinner?"), (2025, 12, 12, 19, 30));
        assert_eq!(ymdhm("17/01/26, 17:54 - A: hi"), (2026, 1, 17, 17, 54));
        assert_eq!(ymdhm("16/03/2024 18:49 - A: hi"), (2024, 3, 16, 18, 49));
        assert_eq!(ymdhm("17/08/2024 9:45 da noite - A: hi"), (2024, 8, 17, 21, 45));
        assert_eq!(ymdhm("15.01.26, 15:45 - Jonas: Bin unterwegs"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("19.09.24, 1:15 nachm. - A: hi"), (2024, 9, 19, 13, 15));
        assert_eq!(ymdhm("28/12/2022, 9:10 soir - A: hi"), (2022, 12, 28, 21, 10));
        assert_eq!(ymdhm("2024-07-12, 18 h 39 - A: hi"), (2024, 7, 12, 18, 39));
        assert_eq!(ymdhm("14.08.24, 23.12 - Giorgio: Buonanotte"), (2024, 8, 14, 23, 12));
        assert_eq!(ymdhm("2026/01/15, 15:45 - Ji-woo: 네, 알겠어요"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("١٧/٤/٢٠٢٦، ١٨:٢٨ - Karim: تمام"), (2026, 4, 17, 18, 28));
        assert_eq!(ymdhm("۱۷/۴/۲۰۲۶، ۱۸:۲۸ - Ali: سلام"), (2026, 4, 17, 18, 28));
        assert_eq!(ymdhm("15-01-2026, 15:45 - Tomás: Hi there"), (2026, 1, 15, 15, 45));
        assert_eq!(ymdhm("15. 08. 2026. 13:27 - A: hi"), (2026, 8, 15, 13, 27));
        assert_eq!(ymdhm("23. 2. 26, 17:59 - A: hi"), (2026, 2, 23, 17, 59));
        assert_eq!(ymdhm("12/12/25, 12:05 at night - A: hi"), (2025, 12, 12, 0, 5));
        assert_eq!(ymdhm("2025/8/20 下午7:27 - A: hi"), (2025, 8, 20, 19, 27));
    }

    #[test]
    fn rest_is_what_follows_the_header() {
        let (_, rest) = ts("15.01.26, 15:45 - Jonas: Bin - unterwegs");
        assert_eq!(rest, "Jonas: Bin - unterwegs");
        let (_, rest) = ts("[15.01.26, 15:45:00] \u{200e}image omitted");
        assert_eq!(rest, "\u{200e}image omitted");
    }

    #[test]
    fn ordinary_text_is_not_a_header() {
        for line in [
            "just some text",
            "12 - 4 = 8",
            "[link] see you at 10:30",
            "15/01/2026 - nothing else",
            "[99/99/9999, 99:99:99] A: x",
            "",
            "- - - - -",
        ] {
            let ok = split_header(line)
                .and_then(|(raw, _)| Resolver::infer(&[&raw]).stamp(&raw))
                .is_some();
            assert!(!ok, "{line:?} wrongly accepted");
        }
    }

    #[test]
    fn thai_buddhist_years() {
        assert_eq!(ymdhm("[18/09/69 BE, 14:31:55] A: hi"), (2026, 9, 18, 14, 31));
        assert_eq!(ymdhm("18/09/2569 BE, 14:31 - A: hi"), (2026, 9, 18, 14, 31));
        assert_eq!(ymdhm("[18/09/69 BE, 2:31:55 p. m.] A: hi"), (2026, 9, 18, 14, 31));
    }

    #[test]
    fn order_is_inferred_from_the_whole_file() {
        let lines = ["[05/03/2026, 10:00:00] A: x", "[13/03/2026, 10:00:00] A: y"];
        let raws: Vec<RawStamp> = lines.iter().map(|l| split_header(l).unwrap().0).collect();
        let refs: Vec<&RawStamp> = raws.iter().collect();
        let r = Resolver::infer(&refs);
        let t = r.stamp(&raws[0]).unwrap();
        assert_eq!((t.day, t.month), (5, 3)); // 13 can only be a day → day first

        let lines = ["[03/05/2026, 10:00:00] A: x", "[03/13/2026, 10:00:00] A: y"];
        let raws: Vec<RawStamp> = lines.iter().map(|l| split_header(l).unwrap().0).collect();
        let refs: Vec<&RawStamp> = raws.iter().collect();
        let t = Resolver::infer(&refs).stamp(&raws[0]).unwrap();
        assert_eq!((t.month, t.day), (3, 5)); // 13 can only be a day → month first
    }

    #[test]
    fn ambiguous_dates_use_chronological_order() {
        // Every day ≤ 12. Read month-first the dates would jump back
        // (Mar 2 → Apr 2 → Mar 3), read day-first they only increase.
        let lines = [
            "[03/02/2026, 10:00:00] A: x",
            "[04/02/2026, 10:00:00] A: x",
            "[03/03/2026, 10:00:00] A: x",
            "[04/03/2026, 10:00:00] A: x",
        ];
        let raws: Vec<RawStamp> = lines.iter().map(|l| split_header(l).unwrap().0).collect();
        let refs: Vec<&RawStamp> = raws.iter().collect();
        let t = Resolver::infer(&refs).stamp(&raws[0]).unwrap();
        assert_eq!((t.day, t.month), (3, 2));
    }

    #[test]
    fn date_string_is_locale_neutral() {
        let (t, _) = ts("[4. 11. 2025., 10:00:00] A: x");
        assert_eq!(t.date_string(), "4 Nov 2025");
        assert_eq!(t.day_key(), (2025, 11, 4));
    }
}
