//! Parsers for the few things that come from the network, and for Steam's own files.
use crate::date::{Date, DAY};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Town {
    pub name: String,
    pub region: String,
    pub lat: f64,
    pub lon: f64,
}

/// Open-Meteo's geocoding answer: every town of that name, so the user can pick.
pub fn towns(json: &str) -> Vec<Town> {
    let v: Value = serde_json::from_str(json).unwrap_or_default();
    let s = |x: &Value, k: &str| x.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let region = [s(t, "admin1"), s(t, "country")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
            Some(Town { name: s(t, "name"), region, lat: t["latitude"].as_f64()?, lon: t["longitude"].as_f64()? })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sky {
    Clear,
    Partly,
    Cloudy,
    Fog,
    Rain,
    Snow,
    Storm,
}

pub fn sky(code: i64) -> Sky {
    match code {
        0 | 1 => Sky::Clear,
        2 => Sky::Partly,
        45 | 48 => Sky::Fog,
        51..=67 | 80..=82 => Sky::Rain,
        71..=77 | 85 | 86 => Sky::Snow,
        95.. => Sky::Storm,
        _ => Sky::Cloudy,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Weather {
    pub temp: f32,
    pub feels: f32,
    pub wind: f32,
    pub humidity: f32,
    pub sky: Sky,
    pub day: bool,
    /// Local hour, temperature, sky, chance of rain.
    pub hours: Vec<(u8, f32, Sky, f32)>,
    /// Date, low, high, sky.
    pub days: Vec<(Date, f32, f32, Sky)>,
}

pub fn weather(json: &str) -> Option<Weather> {
    let v: Value = serde_json::from_str(json).ok()?;
    let c = v.get("current")?;
    let f = |x: &Value| x.as_f64().unwrap_or(0.0) as f32;
    let now = c["time"].as_str()?;
    let h = &v["hourly"];
    let hours = h["time"]
        .as_array()?
        .iter()
        .enumerate()
        .filter(|(_, t)| t.as_str().is_some_and(|t| t >= now.get(..13).unwrap_or(now)))
        .take(24)
        .filter_map(|(i, t)| Some((t.as_str()?.get(11..13)?.parse().ok()?, f(&h["temperature_2m"][i]), sky(h["weather_code"][i].as_i64()?), f(&h["precipitation_probability"][i]))))
        .collect();
    let d = &v["daily"];
    let days = d["time"]
        .as_array()?
        .iter()
        .enumerate()
        .filter_map(|(i, t)| Some((Date::parse(t.as_str()?)?, f(&d["temperature_2m_min"][i]), f(&d["temperature_2m_max"][i]), sky(d["weather_code"][i].as_i64()?))))
        .collect();
    Some(Weather {
        temp: f(&c["temperature_2m"]),
        feels: f(&c["apparent_temperature"]),
        wind: f(&c["wind_speed_10m"]),
        humidity: f(&c["relative_humidity_2m"]),
        sky: sky(c["weather_code"].as_i64()?),
        day: c["is_day"].as_i64() != Some(0),
        hours,
        days,
    })
}

/// The public contributions calendar of a GitHub profile: `(date, level 0-4, count)`, oldest first.
pub fn contributions(html: &str) -> Vec<(Date, u8, u32)> {
    let attr = |tag: &str, k: &str| -> Option<String> {
        let s = tag.find(&format!("{k}=\""))? + k.len() + 2;
        Some(tag[s..].split('"').next()?.to_string())
    };
    let mut counts = std::collections::HashMap::new();
    for t in html.split("<tool-tip").skip(1) {
        let (Some(id), Some(text)) = (attr(t.split('>').next().unwrap_or(""), "for"), t.split('>').nth(1)) else { continue };
        let n = text.trim_start().split(' ').next().unwrap_or("").replace(',', "").parse::<u32>().unwrap_or(0);
        counts.insert(id, n);
    }
    let mut out: Vec<_> = html
        .split("<td")
        .skip(1)
        .filter_map(|t| {
            let tag = t.split('>').next()?;
            let date = Date::parse(&attr(tag, "data-date")?)?;
            let n = attr(tag, "id").and_then(|id| counts.get(&id).copied()).unwrap_or(0);
            Some((date, attr(tag, "data-level")?.parse().ok()?, n))
        })
        .collect();
    out.sort();
    out
}

/// Parses a GitHub ISO-8601 UTC timestamp like `2026-12-06T14:41:55Z` into Unix seconds.
fn iso_utc(s: &str) -> Option<i64> {
    let day = Date::parse(s.get(..10)?)?;
    let mut t = day.days() * DAY;
    if s.len() >= 19 {
        let h = s.get(11..13)?.parse::<i64>().ok()?;
        let m = s.get(14..16)?.parse::<i64>().ok()?;
        let sec = s.get(17..19)?.parse::<i64>().ok()?;
        t += h * 3600 + m * 60 + sec;
    }
    Some(t)
}

/// Authenticated GitHub GraphQL contributions for `user`, merging private repo commits even when
/// "Include private contributions on my profile" is off on GitHub.
pub fn contributions_graphql(json: &str, user: &str, to_local: impl Fn(i64) -> i64) -> Option<Vec<(Date, u8, u32)>> {
    let v: Value = serde_json::from_str(json).ok()?;
    let viewer = v.pointer("/data/viewer")?;
    let login = viewer.get("login").and_then(Value::as_str)?;
    if !login.eq_ignore_ascii_case(user) {
        return None;
    }
    let cc = viewer.get("contributionsCollection")?;
    let calendar_has_private = cc.get("restrictedContributionsCount").and_then(Value::as_u64).unwrap_or(0) > 0
        || cc
            .get("commitContributionsByRepository")
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|r| r.pointer("/repository/isPrivate").and_then(Value::as_bool) == Some(true)));

    let mut days = std::collections::BTreeMap::<Date, u32>::new();
    for week in cc.pointer("/contributionCalendar/weeks").and_then(Value::as_array).into_iter().flatten() {
        for day in week.get("contributionDays").and_then(Value::as_array).into_iter().flatten() {
            let Some(date) = day.get("date").and_then(Value::as_str).and_then(Date::parse) else { continue };
            let count = day.get("contributionCount").and_then(Value::as_u64).unwrap_or(0) as u32;
            days.insert(date, count);
        }
    }
    if days.is_empty() {
        return None;
    }

    let mut priv_counts = std::collections::BTreeMap::<Date, u32>::new();
    for repo in viewer.pointer("/repositories/nodes").and_then(Value::as_array).into_iter().flatten() {
        if repo.get("isPrivate").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let commits = repo.pointer("/defaultBranchRef/target/history/nodes").and_then(Value::as_array);
        for c in commits.into_iter().flatten() {
            let author = c.pointer("/author/user/login").and_then(Value::as_str).unwrap_or("");
            if !author.eq_ignore_ascii_case(login) {
                continue;
            }
            if let Some(ts) = c.get("committedDate").and_then(Value::as_str).and_then(iso_utc) {
                let d = Date::of(to_local(ts));
                *priv_counts.entry(d).or_insert(0) += 1;
            }
        }
    }

    for (d, n) in priv_counts {
        if !days.contains_key(&d) {
            continue;
        }
        let e = days.entry(d).or_insert(0);
        if calendar_has_private {
            *e = (*e).max(n);
        } else {
            *e += n;
        }
    }

    let max = days.values().copied().max().unwrap_or(1).max(1) as f32;
    let out = days
        .into_iter()
        .map(|(d, n)| {
            let level = if n == 0 {
                0
            } else {
                let r = n as f32 / max;
                if r <= 0.25 {
                    1
                } else if r <= 0.5 {
                    2
                } else if r <= 0.75 {
                    3
                } else {
                    4
                }
            };
            (d, level, n)
        })
        .collect();
    Some(out)
}

/// `"key" "value"` pairs anywhere in a Valve KeyValues file.
pub fn vdf<'a>(text: &'a str, key: &str) -> Vec<&'a str> {
    text.lines()
        .filter_map(|l| {
            let mut q = l.split('"');
            q.next()?;
            let k = q.next()?;
            q.next()?;
            let v = q.next()?;
            k.eq_ignore_ascii_case(key).then_some(v)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picks_a_london() {
        let t = towns(
            r#"{"results":[{"name":"London","admin1":"England","country":"United Kingdom","latitude":51.5,"longitude":-0.1},{"name":"London","admin1":"Ontario","country":"Canada","latitude":42.9,"longitude":-81.2}]}"#,
        );
        assert_eq!(t[1].region, "Ontario, Canada");
        assert!(towns("{}").is_empty() && towns("x").is_empty());
    }
    #[test]
    fn reads_weather() {
        let w = weather(
            r#"{"current":{"time":"2026-12-24T11:15","temperature_2m":5.1,"apparent_temperature":2.0,"wind_speed_10m":9,"relative_humidity_2m":80,"weather_code":61,"is_day":1},
          "hourly":{"time":["2026-12-24T10:00","2026-12-24T11:00","2026-12-24T12:00"],"temperature_2m":[4,5,6],"weather_code":[3,61,0],"precipitation_probability":[1,2,3]},
          "daily":{"time":["2026-12-24"],"temperature_2m_min":[1],"temperature_2m_max":[7],"weather_code":[95]}}"#,
        )
        .unwrap();
        assert_eq!((w.sky, w.hours.len(), w.hours[0].0, w.days[0].3), (Sky::Rain, 2, 11, Sky::Storm));
        assert!(weather("{}").is_none());
    }
    #[test]
    fn reads_contributions() {
        let h = r#"<td data-date="2026-12-24" id="d-0-1" data-level="3" role="x"></td><td data-date="2026-12-23" id="d-0-0" data-level="0"></td>
          <tool-tip id="t1" for="d-0-1" x>13 contributions on December 24th.</tool-tip><tool-tip for="d-0-0">No contributions on December 23rd.</tool-tip>"#;
        assert_eq!(contributions(h), [(Date::new(2026, 12, 23), 0, 0), (Date::new(2026, 12, 24), 3, 13)]);
    }
    #[test]
    fn graphql_merges_private_commits() {
        let j = r#"{"data":{"viewer":{"login":"ZESCHO","contributionsCollection":{"restrictedContributionsCount":0,"commitContributionsByRepository":[],"contributionCalendar":{"weeks":[{"contributionDays":[{"date":"2026-12-05","contributionCount":0},{"date":"2026-12-06","contributionCount":1}]}]}},"repositories":{"nodes":[{"isPrivate":true,"defaultBranchRef":{"target":{"history":{"nodes":[{"committedDate":"2026-12-05T20:00:00Z","author":{"user":{"login":"ZESCHO"}}},{"committedDate":"2026-12-06T14:00:00Z","author":{"user":{"login":"ZESCHO"}}},{"committedDate":"2026-12-06T15:00:00Z","author":{"user":{"login":"someone-else"}}}]}}}}]}}}}"#;
        // +05:30 shifts 2026-12-05T20:00:00Z into 2026-12-06 local time.
        let v = contributions_graphql(j, "zescho", |t| t + 5 * 3600 + 1800).unwrap();
        assert_eq!(v, [(Date::new(2026, 12, 5), 0, 0), (Date::new(2026, 12, 6), 4, 3)]);
        assert_eq!(contributions_graphql(j, "other", |t| t), None);
        // When GitHub already includes private contributions, do not double-count.
        let already = j.replace("\"restrictedContributionsCount\":0", "\"restrictedContributionsCount\":2");
        let v2 = contributions_graphql(&already, "ZESCHO", |t| t).unwrap();
        assert_eq!(v2, [(Date::new(2026, 12, 5), 4, 1), (Date::new(2026, 12, 6), 4, 1)]);
    }
    #[test]
    fn reads_steam() {
        assert_eq!(vdf("\"AppState\"\n{\n\t\"appid\"\t\t\"322170\"\n\t\"name\"\t\t\"Geometry Dash\"\n}", "name"), ["Geometry Dash"]);
    }
}
