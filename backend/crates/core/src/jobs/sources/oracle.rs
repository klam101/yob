//! Oracle Recruiting Cloud careers sites ("Candidate Experience"), read
//! through the JSON their own pages load. A board token is `host/site`, from
//! a careers URL like
//! `https://acme.fa.us2.oraclecloud.com/hcmUI/CandidateExperience/en/sites/CX_1001`.
//!
//! - List: `GET https://{host}/hcmRestApi/resources/latest/recruitingCEJobRequisitions`
//!   with `finder=findReqs;siteNumber={site},limit=200,offset={n}`: title,
//!   posting date and locations with country codes.
//! - Detail: `…/recruitingCEJobRequisitionDetails` with
//!   `finder=ById;Id="{id}",siteNumber={site}`, one per new job.
//! - Sites: `…/recruitingCESites` names a tenant's sites, for careers links
//!   that don't say which one.

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;

use super::stub;
use crate::jobs::{
    http::{FetchError, Fetcher},
    model::{NormalizedJob, Workplace},
    normalize,
};

/// Oracle serves up to 200 jobs per page here.
const PAGE: usize = 200;
/// A safety stop for very large tenants.
const MAX_JOBS: usize = 25_000;
/// The site most tenants use for external candidates.
pub const DEFAULT_SITE: &str = "CX_1";

/// A parsed `host/site` token.
pub struct Site<'a> {
    pub host: &'a str,
    pub site: &'a str,
}

impl<'a> Site<'a> {
    pub fn parse(token: &'a str) -> Option<Self> {
        let (host, site) = token.split_once('/')?;
        let valid = is_oracle_host(host)
            && !site.is_empty()
            && site.len() <= 40
            && site
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        valid.then_some(Self { host, site })
    }

    fn api(&self) -> String {
        format!("https://{}/hcmRestApi/resources/latest", self.host)
    }

    pub fn careers_url(&self) -> String {
        format!(
            "https://{}/hcmUI/CandidateExperience/en/sites/{}",
            self.host, self.site
        )
    }

    pub fn job_url(&self, id: &str) -> String {
        format!("{}/job/{id}", self.careers_url())
    }

    fn list_url(&self, limit: usize, offset: usize) -> String {
        format!(
            "{}/recruitingCEJobRequisitions?onlyData=true&expand=requisitionList.secondaryLocations\
             &finder=findReqs;siteNumber={},limit={limit},offset={offset},sortBy=POSTING_DATES_DESC",
            self.api(),
            self.site
        )
    }
}

/// `acme.fa.us2.oraclecloud.com`, `fa-acme-saasfaprod1.fa.ocs.oraclecloud.com`.
pub fn is_oracle_host(host: &str) -> bool {
    host.ends_with(".oraclecloud.com")
        && host.contains(".fa.")
        && host
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
}

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    pub items: Vec<SearchItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchItem {
    #[serde(default)]
    pub total_jobs_count: usize,
    #[serde(default, rename = "requisitionList")]
    pub requisition_list: Vec<Requisition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Requisition {
    pub id: Option<String>,
    pub title: Option<String>,
    /// "2026-11-30".
    pub posted_date: Option<String>,
    /// "Dallas, TX, United States".
    pub primary_location: Option<String>,
    #[serde(default, rename = "secondaryLocations")]
    pub secondary_locations: Vec<Location>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Location {
    pub name: Option<String>,
}

#[derive(Deserialize)]
pub struct Details {
    #[serde(default)]
    pub items: Vec<Detail>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Detail {
    pub title: Option<String>,
    pub external_description_str: Option<String>,
    pub external_responsibilities_str: Option<String>,
    pub external_qualifications_str: Option<String>,
    /// "2026-11-30T00:14:56+00:00".
    pub external_posted_start_date: Option<String>,
    pub primary_location: Option<String>,
    #[serde(default, rename = "secondaryLocations")]
    pub secondary_locations: Vec<Location>,
    /// "Full time".
    pub job_schedule: Option<String>,
    /// "On-site", "Hybrid", "Remote".
    pub workplace_type: Option<String>,
    /// Extra fields each employer defines; pay ranges often live here
    /// ("Pay Range for California": "$148940.00 to $223300.00").
    #[serde(default, rename = "requisitionFlexFields")]
    pub flex_fields: Vec<FlexField>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct FlexField {
    pub prompt: Option<String>,
    pub value: Option<String>,
}

/// Flex fields about pay, as HTML paragraphs added to the description.
fn pay_fields(fields: &[FlexField]) -> String {
    fields
        .iter()
        .filter_map(|f| {
            let prompt = f.prompt.as_deref()?.trim();
            let value = f.value.as_deref()?.trim();
            let lower = prompt.to_lowercase();
            let pay = ["pay", "salary", "compensation", "wage", "hourly rate"]
                .iter()
                .any(|w| lower.contains(w));
            (pay && !value.is_empty() && value.len() <= 300).then(|| {
                format!(
                    "<p><strong>{}:</strong> {}</p>",
                    html_escape::encode_text(prompt),
                    html_escape::encode_text(value)
                )
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct Sites {
    #[serde(default)]
    items: Vec<SiteInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SiteInfo {
    site_number: Option<String>,
    status_code: Option<String>,
}

fn invalid_token() -> FetchError {
    FetchError::Invalid("Oracle boards look like host/site".to_owned())
}

/// How many jobs are open, from a one-job page.
pub async fn count(fetcher: &Fetcher, token: &str) -> Result<usize, FetchError> {
    let site = Site::parse(token).ok_or_else(invalid_token)?;
    let search: Search = fetcher.get_json(&site.list_url(1, 0)).await?;
    let item = search
        .items
        .into_iter()
        .next()
        .ok_or(FetchError::NotFound)?;
    Ok(item.total_jobs_count.max(item.requisition_list.len()))
}

/// Every open job as a stub (no description). Ids are the requisition ids.
pub async fn list(fetcher: &Fetcher, token: &str) -> Result<Vec<NormalizedJob>, FetchError> {
    let site = Site::parse(token).ok_or_else(invalid_token)?;
    let mut reqs = Vec::new();
    let mut total = None;
    loop {
        let search: Search = fetcher.get_json(&site.list_url(PAGE, reqs.len())).await?;
        let Some(item) = search.items.into_iter().next() else {
            if reqs.is_empty() {
                return Err(FetchError::NotFound);
            }
            break;
        };
        let got = item.requisition_list.len();
        let total = *total.get_or_insert(item.total_jobs_count);
        reqs.extend(item.requisition_list);
        if got < PAGE || reqs.len() >= total.min(MAX_JOBS) {
            break;
        }
    }
    Ok(parse_list(&site, reqs, Utc::now()))
}

pub fn parse_list(site: &Site, reqs: Vec<Requisition>, now: DateTime<Utc>) -> Vec<NormalizedJob> {
    reqs.into_iter()
        .filter_map(|r| {
            let id = r.id?.trim().to_owned();
            let title = r.title?.trim().to_owned();
            if id.is_empty() || title.is_empty() {
                return None;
            }
            let locations = locations(r.primary_location.as_deref(), &r.secondary_locations);
            let posted = r
                .posted_date
                .as_deref()
                .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc().min(now))
                .unwrap_or(now);
            let apply_url = site.job_url(&id);
            Some(stub(id, title, locations, posted, apply_url))
        })
        .collect()
}

/// The primary location first, then the others, without repeats.
fn locations(primary: Option<&str>, secondary: &[Location]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in primary
        .into_iter()
        .chain(secondary.iter().filter_map(|l| l.name.as_deref()))
    {
        let l = l.trim();
        if !l.is_empty() && !out.iter().any(|x| x == l) {
            out.push(l.to_owned());
        }
    }
    out
}

/// The full job for a stub from [`list`].
pub async fn detail(
    fetcher: &Fetcher,
    token: &str,
    stub: &NormalizedJob,
) -> Result<NormalizedJob, FetchError> {
    let site = Site::parse(token).ok_or_else(invalid_token)?;
    let url = format!(
        "{}/recruitingCEJobRequisitionDetails?expand=all&onlyData=true\
         &finder=ById;Id=%22{}%22,siteNumber={}",
        site.api(),
        stub.source_job_id,
        site.site
    );
    let details: Details = fetcher.get_json(&url).await?;
    // A job closed since the list was read comes back as no items.
    let d = details
        .items
        .into_iter()
        .next()
        .ok_or(FetchError::NotFound)?;
    Ok(parse_detail(stub, d, Utc::now()))
}

pub fn parse_detail(stub: &NormalizedJob, d: Detail, now: DateTime<Utc>) -> NormalizedJob {
    let pay = pay_fields(&d.flex_fields);
    let html = [
        d.external_description_str.as_deref(),
        d.external_responsibilities_str.as_deref(),
        d.external_qualifications_str.as_deref(),
        Some(pay.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let (description_html, description_text) = normalize::clean_html(&html, false);

    let mut locations = locations(d.primary_location.as_deref(), &d.secondary_locations);
    if locations.is_empty() {
        locations = stub.locations.clone();
    }
    let title = d
        .title
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| stub.title.clone());

    let workplace = match d.workplace_type.as_deref().map(str::to_lowercase) {
        Some(w) if w.contains("remote") => Workplace::Remote,
        Some(w) if w.contains("hybrid") => Workplace::Hybrid,
        _ => normalize::infer_workplace(&title, &locations, &description_text),
    };
    let posted_at = super::parse_time(d.external_posted_start_date.as_deref())
        .map(|t| t.min(now))
        .unwrap_or(stub.posted_at);

    let (salary, salary_from_text) = normalize::salary_or_text(None, &description_text);
    NormalizedJob {
        source_job_id: stub.source_job_id.clone(),
        department: None,
        workplace,
        employment_type: normalize::infer_employment(&title, d.job_schedule.as_deref()),
        seniority: normalize::infer_seniority(&title),
        salary,
        salary_from_text,
        content_hash: normalize::content_hash(&title, &locations, &description_text),
        posted_at,
        apply_url: stub.apply_url.clone(),
        title,
        locations,
        description_html,
        description_text,
    }
}

/// The site external candidates use on a tenant, for careers links that
/// only name the host: an active `CX…` site, else [`DEFAULT_SITE`].
pub async fn resolve_site(fetcher: &Fetcher, host: &str) -> String {
    let url = format!("https://{host}/hcmRestApi/resources/latest/recruitingCESites?onlyData=true");
    let sites = match fetcher.get_json::<Sites>(&url).await {
        Ok(s) => s.items,
        Err(_) => return DEFAULT_SITE.to_owned(),
    };
    pick_site(
        sites
            .iter()
            .map(|s| (s.site_number.as_deref(), s.status_code.as_deref())),
    )
}

/// Prefers the default site when active, then any active `CX` site.
fn pick_site<'a>(sites: impl Iterator<Item = (Option<&'a str>, Option<&'a str>)>) -> String {
    let active: Vec<&str> = sites
        .filter(|(_, status)| status.is_some_and(|s| s.eq_ignore_ascii_case("ORA_ACTIVE")))
        .filter_map(|(n, _)| n)
        .filter(|n| n.starts_with("CX"))
        .collect();
    if active.is_empty() || active.contains(&DEFAULT_SITE) {
        DEFAULT_SITE.to_owned()
    } else {
        active[0].to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_and_sites() {
        let s = Site::parse("acme.fa.us2.oraclecloud.com/CX_1001").unwrap();
        assert_eq!(
            s.job_url("42"),
            "https://acme.fa.us2.oraclecloud.com/hcmUI/CandidateExperience/en/sites/CX_1001/job/42"
        );
        assert!(Site::parse("acme.fa.us2.oraclecloud.com").is_none());
        assert!(Site::parse("example.com/CX_1").is_none());
        assert_eq!(
            pick_site(
                [
                    (Some("CX"), Some("ORA_INACTIVE")),
                    (Some("CX_2"), Some("ORA_ACTIVE"))
                ]
                .into_iter()
            ),
            "CX_2"
        );
        assert_eq!(pick_site(std::iter::empty()), "CX_1");
    }
}
