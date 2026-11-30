//! Employers' own career sites: which hiring platform each runs on.
//!
//! Most big employers' "careers" pages are a front end on a hiring platform
//! (Workday, iCIMS, Eightfold...). Given a company's website, the detector
//! reads its home page, follows the careers link (at most a few pages, within
//! `robots.txt`), and recognizes the platform from where links and redirects
//! lead. A platform we read becomes a discovery candidate, verified and added
//! like any other; a platform we don't read yet is recorded, so the coverage
//! report (`./scripts/dev.sh coverage`) shows which adapter to build next.
//!
//! Sites come from a benchmark list of US employers (Wikidata: 1,000 or more
//! employees, with a website) and from companies we only know through job
//! boards (their website from Wikidata facts).

use std::{collections::HashMap, sync::LazyLock, time::Duration};

use regex::Regex;
use serde::Deserialize;
use sqlx::PgPool;
use tokio::task::JoinSet;

use super::{
    discover,
    http::{FetchError, Fetcher, Page},
    model::Platform,
    sources,
};

/// Sites checked at once (each is a different host).
const PARALLEL: usize = 4;
/// Pages read per site at most (home page included).
const MAX_PAGES: usize = 5;
/// Results are kept this long before a site is checked again.
const RECHECK_DAYS: i32 = 30;
/// How often the benchmark list is reloaded from Wikidata.
const BENCHMARK_EVERY_DAYS: i64 = 30;
const IDLE: Duration = Duration::from_secs(10 * 60);

/// Hiring platforms we don't read yet, by the hosts their career sites use.
/// (name, pattern over a lowercased URL or page).
const OTHER_PLATFORMS: &[(&str, &str)] = &[
    ("icims", r"[a-z0-9-]+\.icims\.com"),
    (
        "eightfold",
        r"[a-z0-9-]+\.eightfold\.ai|eightfold\.ai/careers",
    ),
    (
        "phenom",
        r"cdn\.phenompeople\.com|[a-z0-9-]+\.phenompeople\.com|phenom-cdn",
    ),
    (
        "successfactors",
        r"career\d*\.successfactors\.(?:com|eu)|jobs\.sap\.com|[a-z0-9-]+\.jobs2web\.com",
    ),
    ("taleo", r"[a-z0-9-]+\.taleo\.net"),
    (
        "adp",
        r"workforcenow\.adp\.com|myjobs\.adp\.com|recruiting\.adp\.com",
    ),
    (
        "ukg",
        r"recruiting\d*\.ultipro\.com|[a-z0-9-]+\.rec\.pro\.ukg\.net",
    ),
    (
        "dayforce",
        r"jobs\.dayforcehcm\.com|[a-z0-9-]+\.dayforcehcm\.com",
    ),
    ("avature", r"[a-z0-9-]+\.avature\.net"),
    ("jobvite", r"jobs\.jobvite\.com|app\.jobvite\.com"),
    ("paylocity", r"recruiting\.paylocity\.com"),
    ("paycom", r"paycomonline\.net"),
    ("brassring", r"[a-z0-9-]*\.brassring\.com"),
    ("jazzhr", r"[a-z0-9-]+\.applytojob\.com"),
    ("breezy", r"[a-z0-9-]+\.breezy\.hr"),
    ("teamtailor", r"[a-z0-9-]+\.teamtailor\.com"),
    ("personio", r"[a-z0-9-]+\.jobs\.personio\.(?:de|com)"),
    ("rippling", r"ats\.rippling\.com"),
    ("pinpoint", r"[a-z0-9-]+\.pinpointhq\.com"),
    ("paradox", r"[a-z0-9-]+\.paradox\.ai|olivia\.paradox\.ai"),
    ("clearcompany", r"[a-z0-9-]+\.clearcompany\.com"),
    ("applicantpro", r"[a-z0-9-]+\.applicantpro\.com"),
    ("gem", r"jobs\.gem\.com"),
    ("dover", r"app\.dover\.com"),
];

static OTHER: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    OTHER_PLATFORMS
        .iter()
        .map(|(name, p)| (*name, Regex::new(p).expect("platform pattern compiles")))
        .collect()
});

/// A careers link by its text or address.
static CAREERS_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(careers?|jobs?|join (?:us|our team)|work (?:with|for) us|working (?:here|at)|employment|open (?:positions|roles)|job openings|current openings|vacancies|hiring)\b").unwrap()
});
/// On a careers landing page, the link to the actual job list.
static SEARCH_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(search|view|see|browse|explore|find|all)\s+(?:all\s+|our\s+|open\s+|current\s+)*(jobs|openings|positions|roles|opportunities|careers)|job search|open positions|current openings").unwrap()
});
static ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<a\b[^>]*?\bhref\s*=\s*["']([^"'#][^"']*)["'][^>]*>(.*?)</a>"#).unwrap()
});
static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
static JOB_POSTING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)"@type"\s*:\s*\[?\s*"JobPosting""#).unwrap());

/// What a careers site runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detected {
    /// A platform we read; its board.
    Supported(Platform, String),
    /// A platform we don't read yet, with the address that showed it.
    Other(&'static str, String),
    /// No platform, but pages with schema.org JobPosting data.
    JobPosting,
}

/// What one page shows: a platform it links or redirects to, or JobPosting
/// data. A platform we read wins over one we don't.
pub fn detect_page(page: &Page) -> Option<Detected> {
    if let Some((p, t)) = sources::parse_board_url(&page.url)
        // An Oracle tenant without its site: `detect` looks the site up.
        && (sources::plausible_token(&t)
            || (p == Platform::Oracle && sources::oracle::is_oracle_host(&t)))
    {
        return Some(Detected::Supported(p, t));
    }
    if let Some((p, t)) = sources::board_links(&page.body).into_iter().next() {
        return Some(Detected::Supported(p, t));
    }
    let lower_url = page.url.to_lowercase();
    let lower = page.body.to_lowercase();
    for (name, re) in OTHER.iter() {
        if let Some(m) = re.find(&lower_url).or_else(|| re.find(&lower)) {
            return Some(Detected::Other(name, m.as_str().to_owned()));
        }
    }
    JOB_POSTING
        .is_match(&page.body)
        .then_some(Detected::JobPosting)
}

/// Links on a page whose text or address says careers (or, with `search`,
/// the job list), best first, as absolute URLs. Social sites and mail links
/// are skipped.
pub fn careers_links(page: &Page, search: bool) -> Vec<String> {
    let Ok(base) = url::Url::parse(&page.url) else {
        return Vec::new();
    };
    let words: &Regex = if search {
        &SEARCH_WORDS
    } else {
        &CAREERS_WORDS
    };
    let mut scored: Vec<(i32, String)> = Vec::new();
    for c in ANCHOR.captures_iter(&page.body) {
        let href = c[1].trim();
        if href.starts_with("mailto:")
            || href.starts_with("tel:")
            || href.starts_with("javascript:")
        {
            continue;
        }
        let Ok(url) = base.join(&html_unescape(href)) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let host = url.host_str().unwrap_or("").to_lowercase();
        if [
            "linkedin.",
            "facebook.",
            "twitter.",
            "x.com",
            "instagram.",
            "youtube.",
            "glassdoor.",
            "indeed.",
        ]
        .iter()
        .any(|s| host.contains(s))
        {
            continue;
        }
        let text = TAGS.replace_all(&c[2], " ");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let in_text = words.is_match(&text) && text.len() < 60;
        let in_url = words.is_match(url.path()) || words.is_match(&host);
        if !in_text && !in_url {
            continue;
        }
        let mut score = 0;
        if in_text {
            score += 2;
        }
        if in_url {
            score += 1;
        }
        // A link straight to a hiring platform beats a careers landing page.
        if sources::parse_board_url(url.as_str()).is_some()
            || OTHER.iter().any(|(_, re)| re.is_match(&host))
        {
            score += 3;
        }
        let s = url.to_string();
        if let Some(existing) = scored.iter_mut().find(|(_, u)| *u == s) {
            existing.0 = existing.0.max(score);
        } else {
            scored.push((score, s));
        }
    }
    scored.sort_by_key(|s| std::cmp::Reverse(s.0));
    scored.into_iter().map(|(_, u)| u).collect()
}

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&#38;", "&")
        .replace("&#x2F;", "/")
}

// --- robots.txt -------------------------------------------------------------------

/// The Allow and Disallow rules for all crawlers (`User-agent: *`) or for us.
#[derive(Debug, Default)]
pub struct Robots {
    allow: Vec<String>,
    disallow: Vec<String>,
}

impl Robots {
    pub fn parse(text: &str) -> Self {
        let mut robots = Robots::default();
        let mut agents: Vec<String> = Vec::new();
        let mut in_rules = false;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let (key, value) = (key.trim().to_lowercase(), value.trim());
            match key.as_str() {
                "user-agent" => {
                    if in_rules {
                        agents.clear();
                        in_rules = false;
                    }
                    agents.push(value.to_lowercase());
                }
                "allow" | "disallow" => {
                    in_rules = true;
                    let ours = agents.iter().any(|a| a == "*" || a.starts_with("yob"));
                    if ours && !value.is_empty() {
                        let list = if key == "allow" {
                            &mut robots.allow
                        } else {
                            &mut robots.disallow
                        };
                        list.push(value.to_owned());
                    }
                }
                _ => {}
            }
        }
        robots
    }

    /// Whether a path may be fetched: the longest matching rule wins.
    pub fn allows(&self, path: &str) -> bool {
        let longest = |rules: &[String]| {
            rules
                .iter()
                .filter(|r| path.starts_with(r.trim_end_matches('*').trim_end_matches('$')))
                .map(String::len)
                .max()
        };
        match (longest(&self.allow), longest(&self.disallow)) {
            (_, None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(d)) => a >= d,
        }
    }
}

// --- detection ------------------------------------------------------------------

/// The result of looking at one site.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Found {
        detected: Detected,
        careers_url: String,
    },
    /// No careers platform recognized.
    None,
    /// robots.txt asks crawlers to stay off the whole site.
    Blocked,
}

/// Reads a site's home page and careers pages and names its platform.
pub async fn detect(fetcher: &Fetcher, website: &str) -> Result<Outcome, FetchError> {
    let home =
        normalize_website(website).ok_or_else(|| FetchError::Invalid("not a website".into()))?;
    let origin = home.origin().ascii_serialization();
    let robots = match fetcher.get_text_once(&format!("{origin}/robots.txt")).await {
        Ok(text) => Robots::parse(&text),
        Err(_) => Robots::default(),
    };
    if !robots.allows("/") && !robots.allows("/careers") {
        return Ok(Outcome::Blocked);
    }

    let mut seen: Vec<String> = Vec::new();
    let mut queue: Vec<String> = vec![home.to_string()];
    let host = home
        .host_str()
        .unwrap_or("")
        .trim_start_matches("www.")
        .to_owned();
    // Common careers addresses, tried when the home page links nowhere useful.
    let fallbacks = [
        format!("{origin}/careers"),
        format!("https://careers.{host}/"),
        format!("https://jobs.{host}/"),
    ];
    let mut job_posting_at: Option<String> = None;
    let mut pages = 0;
    let mut i = 0;
    while i < queue.len() && pages < MAX_PAGES {
        let url = queue[i].clone();
        i += 1;
        if seen.contains(&url) {
            continue;
        }
        seen.push(url.clone());
        if let Ok(u) = url::Url::parse(&url)
            && u.host_str().map(|h| h.trim_start_matches("www.")) == Some(host.as_str())
            && !robots.allows(u.path())
        {
            continue;
        }
        pages += 1;
        let page = match fetcher.get_page(&url).await {
            Ok(p) => p,
            Err(FetchError::NotFound | FetchError::Invalid(_)) => continue,
            // The home page itself failing is an error worth retrying later.
            Err(e) if i == 1 => return Err(e),
            Err(_) => continue,
        };
        match detect_page(&page) {
            Some(Detected::JobPosting) => {
                job_posting_at.get_or_insert(page.url.clone());
            }
            Some(Detected::Supported(Platform::Oracle, host)) if !host.contains('/') => {
                let site = sources::oracle::resolve_site(fetcher, &host).await;
                return Ok(Outcome::Found {
                    detected: Detected::Supported(Platform::Oracle, format!("{host}/{site}")),
                    careers_url: page.url,
                });
            }
            Some(d) => {
                return Ok(Outcome::Found {
                    detected: d,
                    careers_url: page.url,
                });
            }
            None => {}
        }
        // From the home page, careers links; from a careers page, the job list.
        let next = careers_links(&page, i > 1);
        let take = if i == 1 { 2 } else { 1 };
        for link in next.into_iter().take(take) {
            if !queue.contains(&link) {
                queue.push(link);
            }
        }
        if i == 1 {
            for f in &fallbacks {
                if !queue.contains(f) {
                    queue.push(f.clone());
                }
            }
        }
    }
    Ok(match job_posting_at {
        Some(url) => Outcome::Found {
            detected: Detected::JobPosting,
            careers_url: url,
        },
        None => Outcome::None,
    })
}

/// "www.Acme.com/en-us/main" -> `https://www.acme.com/`.
pub fn normalize_website(website: &str) -> Option<url::Url> {
    let w = website.trim();
    let with_scheme = if w.contains("://") {
        w.to_owned()
    } else {
        format!("https://{w}")
    };
    let mut url = url::Url::parse(&with_scheme).ok()?;
    url.host_str()?;
    url.set_scheme("https").ok()?;
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

fn host_of(website: &str) -> Option<String> {
    normalize_website(website).and_then(|u| {
        u.host_str()
            .map(|h| h.trim_start_matches("www.").to_lowercase())
    })
}

// --- the queue --------------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct Due {
    id: i64,
    website: String,
}

/// Checks due sites, a few at a time, forever. Reloads the benchmark list
/// and picks up new board-only companies' websites as it goes.
pub async fn run(pool: PgPool, fetcher: Fetcher) {
    let mut last_benchmark: Option<std::time::Instant> = None;
    let mut running = JoinSet::new();
    loop {
        if last_benchmark.is_none_or(|t| {
            t.elapsed() >= Duration::from_secs(BENCHMARK_EVERY_DAYS as u64 * 86_400)
        }) {
            match load_benchmark(&pool, &fetcher).await {
                Ok(n) => tracing::info!(sites = n, "loaded the employer benchmark"),
                Err(e) => tracing::warn!(error = %e, "loading the employer benchmark failed"),
            }
            last_benchmark = Some(std::time::Instant::now());
        }
        if let Err(e) = add_board_companies(&pool).await {
            tracing::warn!(error = %e, "couldn't add board companies' websites");
        }

        let due: Vec<Due> = match sqlx::query_as(
            "UPDATE employer_sites SET next_check_at = now() + interval '1 hour'
             WHERE id IN (
                 SELECT id FROM employer_sites WHERE next_check_at <= now()
                 ORDER BY (status = 'pending') DESC, employees DESC NULLS LAST, id
                 LIMIT $1 FOR UPDATE SKIP LOCKED
             )
             RETURNING id, website",
        )
        .bind(50_i64)
        .fetch_all(&pool)
        .await
        {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "couldn't claim employer sites");
                tokio::time::sleep(IDLE).await;
                continue;
            }
        };
        if due.is_empty() {
            tokio::time::sleep(IDLE).await;
            continue;
        }
        let (mut found, mut supported) = (0, 0);
        for site in due {
            while running.len() >= PARALLEL {
                if let Some(Ok(Some(s))) = running.join_next().await {
                    found += 1;
                    supported += i32::from(s);
                }
            }
            let (pool, fetcher) = (pool.clone(), fetcher.clone());
            running.spawn(async move { check_site(&pool, &fetcher, site.id, &site.website).await });
        }
        while let Some(r) = running.join_next().await {
            if let Ok(Some(s)) = r {
                found += 1;
                supported += i32::from(s);
            }
        }
        tracing::info!(found, supported, "checked employer career sites");
    }
}

/// Checks one site and records it. Returns Some(supported) when a platform
/// was found.
async fn check_site(pool: &PgPool, fetcher: &Fetcher, id: i64, website: &str) -> Option<bool> {
    let outcome = detect(fetcher, website).await;
    let result = record(pool, id, &outcome).await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "couldn't record an employer site");
    }
    match outcome {
        Ok(Outcome::Found { detected, .. }) => Some(matches!(detected, Detected::Supported(..))),
        _ => None,
    }
}

/// status, careers URL, platform, token, supported, error.
type Recorded<'a> = (
    &'a str,
    Option<&'a str>,
    Option<&'a str>,
    Option<String>,
    Option<bool>,
    Option<String>,
);

async fn record(pool: &PgPool, id: i64, outcome: &Result<Outcome, FetchError>) -> sqlx::Result<()> {
    let (status, careers, platform, token, supported, error): Recorded = match outcome {
        Ok(Outcome::Found {
            detected,
            careers_url,
        }) => match detected {
            Detected::Supported(p, t) => {
                discover::add_candidates(pool, &[(*p, t.clone())], "careers").await?;
                (
                    "found",
                    Some(careers_url.as_str()),
                    Some(p.as_str()),
                    Some(t.clone()),
                    Some(true),
                    None,
                )
            }
            Detected::Other(name, at) => (
                "found",
                Some(careers_url.as_str()),
                Some(*name),
                Some(at.clone()),
                Some(false),
                None,
            ),
            Detected::JobPosting => (
                "found",
                Some(careers_url.as_str()),
                Some("jobposting"),
                None,
                Some(false),
                None,
            ),
        },
        Ok(Outcome::None) => ("none", None, None, None, None, None),
        Ok(Outcome::Blocked) => ("blocked", None, None, None, None, None),
        Err(e) => ("error", None, None, None, None, Some(e.to_string())),
    };
    sqlx::query(
        "UPDATE employer_sites SET status = $2, careers_url = $3, platform = $4, token = $5,
             supported = $6, error = $7, checked_at = now(),
             next_check_at = now() + make_interval(days => CASE WHEN $2 = 'error' THEN 3 ELSE $8 END)
         WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(careers)
    .bind(platform)
    .bind(token)
    .bind(supported)
    .bind(error)
    .bind(RECHECK_DAYS)
    .execute(pool)
    .await?;
    Ok(())
}

/// Board-only companies (jobs from job boards, no hiring platform of their
/// own) whose website we know, as sites to check.
async fn add_board_companies(pool: &PgPool) -> sqlx::Result<u64> {
    let rows: Vec<(uuid::Uuid, String, String)> = sqlx::query_as(
        "SELECT c.id, c.name, c.website FROM companies c
         WHERE c.platform = 'external' AND c.website IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM employer_sites s WHERE s.company_id = c.id)
           AND EXISTS (SELECT 1 FROM jobs j WHERE j.company_id = c.id AND j.closed_at IS NULL AND j.in_scope)",
    )
    .fetch_all(pool)
    .await?;
    let mut added = 0;
    for (id, name, website) in rows {
        let Some(host) = host_of(&website) else {
            continue;
        };
        added += sqlx::query(
            "INSERT INTO employer_sites (host, website, name, source, company_id)
             VALUES ($1, $2, $3, 'board', $4)
             ON CONFLICT (host) DO UPDATE SET company_id = COALESCE(employer_sites.company_id, EXCLUDED.company_id)",
        )
        .bind(host)
        .bind(&website)
        .bind(&name)
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
    }
    Ok(added)
}

// --- benchmark ------------------------------------------------------------------

const BENCHMARK_QUERY: &str = r#"SELECT ?item ?label ?website (MAX(?emp) AS ?employees) WHERE {
  ?item wdt:P1128 ?emp . FILTER(?emp >= 1000)
  ?item wdt:P17 wd:Q30 .
  ?item wdt:P856 ?website .
  FILTER NOT EXISTS { ?item wdt:P576 [] }
  ?item rdfs:label ?label FILTER(LANG(?label) = "en")
} GROUP BY ?item ?label ?website"#;

#[derive(Deserialize)]
struct Answer {
    results: Results,
}
#[derive(Deserialize)]
struct Results {
    bindings: Vec<HashMap<String, Value>>,
}
#[derive(Deserialize)]
struct Value {
    value: String,
}

/// US employers with 1,000 or more employees and a website, from Wikidata,
/// as sites to check. One row per host; the biggest headcount wins.
async fn load_benchmark(pool: &PgPool, fetcher: &Fetcher) -> anyhow::Result<usize> {
    let url = url::Url::parse_with_params(
        "https://query.wikidata.org/sparql",
        &[("query", BENCHMARK_QUERY), ("format", "json")],
    )?;
    let answer: Answer = fetcher.get_json(url.as_str()).await?;
    let mut best: HashMap<String, (String, String, String, i32)> = HashMap::new();
    for row in answer.results.bindings {
        let get = |k: &str| row.get(k).map(|v| v.value.clone()).unwrap_or_default();
        let (website, label, item) = (get("website"), get("label"), get("item"));
        let employees = get("employees").parse::<f64>().unwrap_or(0.0) as i32;
        let Some(host) = host_of(&website) else {
            continue;
        };
        let qid = item.rsplit('/').next().unwrap_or(&item).to_owned();
        if best.get(&host).is_none_or(|b| employees > b.3) {
            best.insert(host, (website, label, qid, employees));
        }
    }
    let n = best.len();
    for (host, (website, label, qid, employees)) in best {
        sqlx::query(
            "INSERT INTO employer_sites (host, website, name, source, wikidata_id, employees)
             VALUES ($1, $2, $3, 'benchmark', $4, $5)
             ON CONFLICT (host) DO UPDATE SET
                 wikidata_id = EXCLUDED.wikidata_id,
                 employees = EXCLUDED.employees,
                 source = CASE WHEN employer_sites.source = 'board' THEN 'board' ELSE 'benchmark' END",
        )
        .bind(host)
        .bind(website)
        .bind(label)
        .bind(qid)
        .bind(employees)
        .execute(pool)
        .await?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, body: &str) -> Page {
        Page {
            url: url.to_owned(),
            body: body.to_owned(),
        }
    }

    #[test]
    fn platforms_from_redirects_and_links() {
        let d = detect_page(&page(
            "https://acme.wd5.myworkdayjobs.com/en-US/External",
            "",
        ));
        assert_eq!(
            d,
            Some(Detected::Supported(
                Platform::Workday,
                "acme/wd5/External".into()
            ))
        );
        let d = detect_page(&page(
            "https://www.acme.com/careers",
            r#"<a href="https://boards.greenhouse.io/acme">Open roles</a>"#,
        ));
        assert_eq!(
            d,
            Some(Detected::Supported(Platform::Greenhouse, "acme".into()))
        );
        let d = detect_page(&page(
            "https://careers.acme.com/",
            r#"<a href="https://acme.fa.us2.oraclecloud.com/hcmUI/CandidateExperience/en/sites/CX_1001/requisitions">Search jobs</a>"#,
        ));
        assert_eq!(
            d,
            Some(Detected::Supported(
                Platform::Oracle,
                "acme.fa.us2.oraclecloud.com/CX_1001".into()
            ))
        );
        // A redirect to the tenant alone; `detect` then looks up the site.
        let d = detect_page(&page(
            "https://acme.fa.us2.oraclecloud.com/hcmUI/CandidateExperience",
            "",
        ));
        assert_eq!(
            d,
            Some(Detected::Supported(
                Platform::Oracle,
                "acme.fa.us2.oraclecloud.com".into()
            ))
        );
        let d = detect_page(&page("https://careers-acme.icims.com/jobs/search", ""));
        assert!(matches!(d, Some(Detected::Other("icims", _))), "{d:?}");
        let d = detect_page(&page(
            "https://careers.acme.com/",
            r#"<script src="https://cdn.phenompeople.com/CareerConnectResources/x.js"></script>"#,
        ));
        assert!(matches!(d, Some(Detected::Other("phenom", _))), "{d:?}");
        let d = detect_page(&page("https://acme.eightfold.ai/careers", ""));
        assert!(matches!(d, Some(Detected::Other("eightfold", _))), "{d:?}");
        let d = detect_page(&page(
            "https://www.acme.com/jobs/1",
            r#"<script type="application/ld+json">{"@context":"https://schema.org","@type":"JobPosting","title":"x"}</script>"#,
        ));
        assert_eq!(d, Some(Detected::JobPosting));
        assert_eq!(
            detect_page(&page("https://www.acme.com/", "<p>Hello</p>")),
            None
        );
    }

    #[test]
    fn careers_links_best_first() {
        let home = page(
            "https://www.acme.com/",
            r#"<a href="/about">About</a>
               <a href="https://www.linkedin.com/company/acme/jobs">Jobs</a>
               <a href="/careers">Careers</a>
               <a href="mailto:jobs@acme.com">Email</a>
               <a href="https://acme.wd1.myworkdayjobs.com/Acme">Join our team</a>"#,
        );
        let links = careers_links(&home, false);
        assert_eq!(links[0], "https://acme.wd1.myworkdayjobs.com/Acme");
        assert!(links.contains(&"https://www.acme.com/careers".to_owned()));
        assert!(
            !links
                .iter()
                .any(|l| l.contains("linkedin") || l.starts_with("mailto"))
        );
        let careers = page(
            "https://www.acme.com/careers",
            r#"<a href="/team">Our team</a><a href="https://jobs.acme.com/search">Search all jobs</a>"#,
        );
        assert_eq!(
            careers_links(&careers, true),
            ["https://jobs.acme.com/search"]
        );
    }

    #[test]
    fn robots_rules() {
        let r = Robots::parse(
            "User-agent: Googlebot\nDisallow: /\n\nUser-agent: *\nDisallow: /private\nAllow: /private/careers\n",
        );
        assert!(r.allows("/"));
        assert!(r.allows("/careers"));
        assert!(!r.allows("/private/x"));
        assert!(r.allows("/private/careers/jobs"));
        let r = Robots::parse("User-agent: *\nDisallow: /\n");
        assert!(!r.allows("/careers"));
        assert!(Robots::parse("").allows("/anything"));
    }

    #[test]
    fn websites() {
        assert_eq!(
            normalize_website("http://www.Acme.com/en-us/main?x=1")
                .unwrap()
                .as_str(),
            "https://www.acme.com/"
        );
        assert_eq!(
            host_of("https://www.caci.com/").as_deref(),
            Some("caci.com")
        );
        assert!(normalize_website("not a url at all").is_none());
    }
}
