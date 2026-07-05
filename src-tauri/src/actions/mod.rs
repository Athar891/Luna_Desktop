use chrono::{Duration, Local, NaiveTime, TimeZone};

#[derive(Debug, Clone, PartialEq)]
pub struct ReminderSlots {
    pub text: String,
    pub when_label: String,
    /// ISO-ish "YYYY-MM-DD HH:MM:SS" in local time, if a concrete time could be parsed.
    pub remind_at: Option<String>,
}

fn extract_text(input: &str) -> String {
    // Prefer the trailing clause after an em-dash or " - ", matching the canonical
    // "...for tomorrow at 9am — call the dentist" phrasing.
    for sep in ["—", " - "] {
        if let Some(idx) = input.rfind(sep) {
            let candidate = input[idx + sep.len()..].trim();
            if !candidate.is_empty() {
                return candidate.trim_matches(|c: char| c == '"' || c == '\'').to_string();
            }
        }
    }
    // Fall back to "remind me to X" / "reminder to X" phrasing.
    let re = regex::Regex::new(r"(?i)\bto\s+(.+)$").unwrap();
    if let Some(caps) = re.captures(input) {
        return caps[1].trim().to_string();
    }
    // Last resort: strip a leading trigger phrase and use what's left.
    let re = regex::Regex::new(r"(?i)^\s*(create|set|add)\s+(a\s+)?reminder\s*").unwrap();
    re.replace(input, "").trim().to_string()
}

fn extract_time(input: &str) -> Option<NaiveTime> {
    let re = regex::Regex::new(r"(?i)\b(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b").unwrap();
    let caps = re.captures(input)?;
    let mut hour: u32 = caps[1].parse().ok()?;
    let minute: u32 = caps.get(2).map(|m| m.as_str().parse().unwrap_or(0)).unwrap_or(0);
    let is_pm = caps[3].eq_ignore_ascii_case("pm");
    if is_pm && hour != 12 {
        hour += 12;
    }
    if !is_pm && hour == 12 {
        hour = 0;
    }
    NaiveTime::from_hms_opt(hour, minute, 0)
}

pub fn parse_reminder(input: &str) -> ReminderSlots {
    let text = extract_text(input);
    let lc = input.to_lowercase();
    let time = extract_time(input);

    let is_tomorrow = lc.contains("tomorrow");
    let is_today = lc.contains("today");

    let now = Local::now();
    let (day_label, date) = if is_tomorrow {
        ("Tomorrow", now.date_naive() + Duration::days(1))
    } else if is_today {
        ("Today", now.date_naive())
    } else if let Some(t) = time {
        // Bare time with no day word: assume today, roll to tomorrow if already past.
        if t <= now.time() {
            ("Tomorrow", now.date_naive() + Duration::days(1))
        } else {
            ("Today", now.date_naive())
        }
    } else {
        ("", now.date_naive())
    };

    let (when_label, remind_at) = match (day_label, time) {
        ("", None) => ("Not specified".to_string(), None),
        (day, None) => (day.to_string(), None),
        ("", Some(t)) => (format!("Today · {}", t.format("%-I:%M %p")), local_datetime_string(date, t)),
        (day, Some(t)) => (format!("{day} · {}", t.format("%-I:%M %p")), local_datetime_string(date, t)),
    };

    ReminderSlots { text, when_label, remind_at }
}

fn local_datetime_string(date: chrono::NaiveDate, time: NaiveTime) -> Option<String> {
    let naive = date.and_time(time);
    Local.from_local_datetime(&naive).single().map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_demo_phrase() {
        let s = parse_reminder("Create a reminder for tomorrow at 9am — call the dentist");
        assert_eq!(s.text, "call the dentist");
        assert_eq!(s.when_label, "Tomorrow · 9:00 AM");
        assert!(s.remind_at.is_some());
    }

    #[test]
    fn remind_me_to_phrasing() {
        let s = parse_reminder("Remind me to water the plants today at 6pm");
        assert!(s.text.contains("water the plants"));
        assert_eq!(s.when_label, "Today · 6:00 PM");
    }

    #[test]
    fn no_time_falls_back_to_day_only() {
        let s = parse_reminder("Create a reminder for tomorrow — pay rent");
        assert_eq!(s.text, "pay rent");
        assert_eq!(s.when_label, "Tomorrow");
        assert!(s.remind_at.is_none());
    }

    #[test]
    fn nothing_parseable_is_explicit() {
        let s = parse_reminder("Create a reminder — buy milk");
        assert_eq!(s.when_label, "Not specified");
        assert!(s.remind_at.is_none());
    }
}
