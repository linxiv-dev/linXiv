//! Network enrichment orchestration — `resolve_pdf_metadata` and the
//! PDF-metadata-first identity/enrichment policy over the sources.

use chrono::{NaiveDate, Utc};

use crate::error::{CoreError, Result};
use crate::models::PaperMetadata;
use crate::sources::{doi_resolve, Env, SourceName};

use super::extract::Extracted;
use super::identity::pdf_source_id;
use super::scan::title_similarity;
use super::worker::extract_pdf_metadata_isolated;

// ---------------------------------------------------------------------------
// resolve_pdf_metadata — `resolve_import_pdf`'s seam
// ---------------------------------------------------------------------------

/// Title + a real author name both present (already past the junk filters) —
/// enough to call the PDF's own metadata the record, no network. Year is not
/// required; `split_authors` runs so stray-separator fields like `"; ; "` fail.
fn pdf_metadata_is_sufficient(raw: &Extracted) -> bool {
    raw.title.as_deref().is_some_and(|t| !t.trim().is_empty())
        && raw
            .authors
            .as_deref()
            .is_some_and(|a| !split_authors(a).is_empty())
}

/// Split a PDF Info-dict Author string into names. `;` is unambiguous and wins.
/// Otherwise comma-split with one repair pass: a bare token with no whitespace
/// ("Smith") is re-merged with the next ("John") into "Smith, John", so "Last,
/// First" exports survive while "Alice Smith, Bob Jones" passes untouched.
/// ponytail: a comma list of bare surnames ("Smith, Jones") still merges into
/// one "Last, First" author; true name-parsing needed to fully fix.
fn split_authors(raw: &str) -> Vec<String> {
    if raw.contains(';') {
        return raw
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect();
    }
    let parts: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let mut authors = Vec::with_capacity(parts.len());
    let mut i = 0;
    while i < parts.len() {
        if !parts[i].contains(char::is_whitespace) && i + 1 < parts.len() {
            authors.push(format!("{}, {}", parts[i], parts[i + 1]));
            i += 2;
        } else {
            authors.push(parts[i].to_string());
            i += 1;
        }
    }
    authors
}

/// `Extracted` -> the local-id partial `PaperMetadata`: title, authors, `doi`
/// and published; nothing else is PDF-derived. The page-scanned `doi` is kept.
fn partial_meta_from_raw(local_id: String, raw: &Extracted) -> PaperMetadata {
    let authors: Vec<String> = raw
        .authors
        .as_deref()
        .map(split_authors)
        .unwrap_or_default();

    // Prefer the PDF's own CreationDate/ModificationDate year; failing that, a
    // date held in a source id is still PDF-derived (no network); only then today.
    let published = raw
        .year
        .and_then(|y| NaiveDate::from_ymd_opt(y, 1, 1))
        .or_else(|| raw.source_ids().find_map(|(s, id)| s.ids()?.date(id)))
        .unwrap_or_else(|| Utc::now().date_naive());

    PaperMetadata {
        source_id: local_id,
        version: 1,
        title: raw.title.clone().unwrap_or_default(),
        authors,
        published,
        updated: None,
        summary: String::new(),
        category: None,
        categories: None,
        doi: raw.doi.clone(),
        journal_ref: None,
        comment: None,
        url: None,
        tags: None,
        source: Some("pdf".into()),
        author_orcids: None,
    }
}

/// PDF-metadata-first resolution. Returns `(meta, external_identity)`: `meta`
/// always carries the caller's `local:` id, `external_identity` the upstream
/// `(source_id, version)` when known. When the PDF's title+authors suffice the
/// FIELDS never come from the network; a text-scanned source id/DOI is only a
/// CANDIDATE identity (page 1 can cite someone else's paper), so with
/// `verify_identity` on this makes ONE lookup (source id first, else DOI),
/// adopted only on a >= 0.5 title-similarity match — off, no lookup at all.
/// Insufficient metadata enriches from arXiv/DOI/CrossRef (NOT gated).
async fn resolve_from_extracted(
    local_id: String,
    raw: Extracted,
    env: &Env,
    verify_identity: bool,
) -> Result<(PaperMetadata, Option<(String, i64)>)> {
    if pdf_metadata_is_sufficient(&raw) {
        let external = if verify_identity {
            match identity_candidate(&raw) {
                IdentityCandidate::Id(source, id) => {
                    verify_id_identity(source, id, &raw, env).await
                }
                IdentityCandidate::Doi(doi) => verify_doi_identity(doi, &raw, env).await,
                IdentityCandidate::None => None,
            }
        } else {
            None
        };
        tracing::debug!(
            local_id = %local_id,
            external = ?external,
            verify_identity,
            "pdf metadata sufficient: resolved main fields from the PDF, no field-level network enrichment"
        );
        return Ok((partial_meta_from_raw(local_id, &raw), external));
    }
    tracing::debug!(
        local_id = %local_id,
        has_title = raw.title.is_some(),
        has_authors = raw.authors.is_some(),
        "pdf metadata insufficient: moving on to enrichment by id, DOI or title"
    );

    // Enrich from an upstream record when a source id / DOI / title matches.
    // external_identity = (enriched.source_id, version) so the importer can
    // dedupe against an existing root; the returned meta keeps the local id.
    if let Some(enriched) = enrich_external(&raw, env).await {
        let external = (!enriched.source_id.is_empty())
            .then(|| (enriched.source_id.clone(), enriched.version));
        let meta = PaperMetadata {
            source_id: local_id,
            version: 1,
            title: if enriched.title.is_empty() {
                raw.title.clone().unwrap_or_default()
            } else {
                enriched.title
            },
            authors: enriched.authors,
            published: enriched.published,
            updated: None,
            summary: enriched.summary,
            category: enriched.category,
            categories: None,
            doi: enriched.doi,
            journal_ref: None,
            comment: None,
            url: enriched.url,
            tags: None,
            source: Some("pdf".into()),
            author_orcids: None,
        };
        return Ok((meta, external));
    }

    // No enrichment either: partial record from whatever extraction did produce.
    Ok((partial_meta_from_raw(local_id, &raw), None))
}

/// At most one identity candidate — source id if found, else DOI. Deliberately
/// NOT "id, then DOI on failure": a failed verification would cost a second
/// round-trip, breaking the one-lookup promise. A citation-only id loses
/// the DOI dedupe chance then — accepted.
enum IdentityCandidate<'a> {
    Id(SourceName, &'a str),
    Doi(&'a str),
    None,
}

fn identity_candidate(raw: &Extracted) -> IdentityCandidate<'_> {
    match (raw.source_ids().next(), raw.doi.as_deref()) {
        (Some((source, id)), _) => IdentityCandidate::Id(source, id),
        (None, Some(doi)) => IdentityCandidate::Doi(doi),
        (None, None) => IdentityCandidate::None,
    }
}

/// The pure decision behind the verify_* fns: is `fetched`'s title like
/// `raw_title` (same 0.5 Jaccard bar as `try_title`)? Keeps a citation
/// or wrong id from being silently adopted as identity.
fn identity_if_title_matches(raw_title: &str, fetched: PaperMetadata) -> Option<(String, i64)> {
    (title_similarity(raw_title, &fetched.title) >= 0.5)
        .then_some((fetched.source_id, fetched.version))
}

/// A page-1-scanned id is only a CANDIDATE (it may be a citation). `None` on
/// any fetch failure or title mismatch — never a wrong identity silently adopted.
async fn verify_id_identity(
    source: SourceName,
    id: &str,
    raw: &Extracted,
    env: &Env,
) -> Option<(String, i64)> {
    let raw_title = raw.title.as_deref()?;
    let fetched = env.fetch(source, id).await.ok()?;
    identity_if_title_matches(raw_title, fetched)
}

/// Same guard for a page-1-scanned DOI; only reached when no source id was found.
async fn verify_doi_identity(doi: &str, raw: &Extracted, env: &Env) -> Option<(String, i64)> {
    let raw_title = raw.title.as_deref()?;
    let fetched = doi_resolve::resolve_doi(doi, env).await.ok()?;
    identity_if_title_matches(raw_title, fetched)
}

/// PDF bytes -> `Extracted` -> `resolve_from_extracted` (split so tests drive a
/// synthetic `Extracted`). `resolve_import_pdf` reads `verify_identity` from
/// `UserSettings::pdf_import_verify_identity_enabled`; no config read here.
pub async fn resolve_pdf_metadata(
    bytes: &[u8],
    env: &Env,
    verify_identity: bool,
) -> Result<(PaperMetadata, Option<(String, i64)>)> {
    // Blocking work (child-process wait, or native FFI on the in-process
    // fallback) — off the executor onto the blocking pool.
    let owned = bytes.to_vec();
    let raw = tokio::task::spawn_blocking(move || extract_pdf_metadata_isolated(&owned))
        .await
        .unwrap_or_default();
    // Only a pdfium format rejection fails the import; worker crash/timeout and
    // a missing libpdfium still degrade to a bare record (can't blame the file).
    if raw.unreadable {
        return Err(CoreError::PdfImport(
            "PDF is corrupt or could not be parsed".into(),
        ));
    }
    let local_id = pdf_source_id(bytes);
    resolve_from_extracted(local_id, raw, env, verify_identity).await
}

/// Upstream enrichment dispatch (first hit wins): source id -> DOI -> title
/// search. Every source error is swallowed and the next is tried; `None`
/// means nothing matched and the caller keeps the partial record.
async fn enrich_external(raw: &Extracted, env: &Env) -> Option<PaperMetadata> {
    for (source, id) in raw.source_ids() {
        if let Ok(m) = env.fetch(source, id).await {
            return Some(m);
        }
    }
    if let Some(doi) = &raw.doi {
        if let Ok(m) = doi_resolve::resolve_doi(doi, env).await {
            return Some(m);
        }
    }
    if let Some(title) = &raw.title {
        if let Some(m) = try_title(title, env).await {
            return Some(m);
        }
    }
    None
}

/// Title search (top 3): first candidate >= 0.5 Jaccard-similar wins,
/// upgraded via `resolve_doi` if its DOI resolves, else taken as-is.
async fn try_title(title: &str, env: &Env) -> Option<PaperMetadata> {
    for candidate in doi_resolve::search_title(title, 3, env).await {
        if !candidate.title.is_empty() && title_similarity(title, &candidate.title) >= 0.5 {
            if let Some(doi) = &candidate.doi {
                if let Ok(m) = doi_resolve::resolve_doi(doi, env).await {
                    return Some(m);
                }
            }
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::pdf_metadata::identity::sha256;
    use std::collections::BTreeMap;

    fn env(dir: &std::path::Path) -> Env {
        Env {
            data_dir: dir.into(),
            mailto: |_| String::new(),
        }
    }

    fn arxiv(id: &str) -> BTreeMap<String, Option<String>> {
        BTreeMap::from([("arxiv_id".into(), Some(id.into()))])
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    // ---- PDF-metadata-first: sufficiency gate + offline identity ----

    #[test]
    fn pdf_metadata_sufficiency_gate() {
        assert!(!pdf_metadata_is_sufficient(&Extracted::default()));

        let full = Extracted {
            title: Some("A Real Title".into()),
            authors: Some("Alice; Bob".into()),
            doi: None,
            year: Some(2026),
            unreadable: false,
            ids: arxiv("2604.21547v1"),
        };
        assert!(pdf_metadata_is_sufficient(&full));

        // Missing title or authors falls through to enrichment instead of
        // counting as a resolved record. Same for stray separators only: the
        // raw authors string is non-blank, but split_authors yields nothing.
        for degraded in [
            Extracted {
                title: None,
                ..full.clone()
            },
            Extracted {
                authors: None,
                ..full.clone()
            },
            Extracted {
                authors: Some("; ; ".into()),
                ..full.clone()
            },
        ] {
            assert!(!pdf_metadata_is_sufficient(&degraded));
        }

        // Year is NOT required: title + authors alone still short-circuits, and
        // an arXiv id's embedded YYMM dates it offline rather than today.
        let no_year = Extracted {
            year: None,
            ..full.clone()
        };
        assert!(pdf_metadata_is_sufficient(&no_year));
        let meta = partial_meta_from_raw("local:x".into(), &no_year);
        assert_eq!(meta.published, NaiveDate::from_ymd_opt(2026, 4, 1).unwrap());

        // No arXiv id either: nothing PDF-derived left, falls back to today.
        let no_year_no_id = Extracted {
            year: None,
            ids: Default::default(),
            ..full.clone()
        };
        let meta = partial_meta_from_raw("local:x".into(), &no_year_no_id);
        assert_eq!(meta.published, Utc::now().date_naive());

        let meta = partial_meta_from_raw("local:x".into(), &full);
        assert_eq!(meta.title, "A Real Title");
        assert_eq!(meta.authors, vec!["Alice", "Bob"]);
        assert_eq!(meta.published, NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        assert_eq!(meta.source.as_deref(), Some("pdf"));

        // A DOI text-scanned off the page is PDF-derived, so it's kept as a
        // plain field even though identity still needs network verification.
        let with_doi = Extracted {
            doi: Some("10.1234/xyz".into()),
            ..full.clone()
        };
        assert_eq!(
            partial_meta_from_raw("local:x".into(), &with_doi)
                .doi
                .as_deref(),
            Some("10.1234/xyz")
        );
    }

    #[test]
    fn split_authors_semicolon_then_comma() {
        // `;` is unambiguous and wins when present.
        assert_eq!(split_authors("Alice; Bob"), vec!["Alice", "Bob"]);
        // No `;`: comma-split; pieces that already look like full names
        // (each has whitespace) are left unmerged.
        assert_eq!(
            split_authors("Alice Smith, Bob Jones"),
            vec!["Alice Smith", "Bob Jones"]
        );
        // A single "Last, First" author (Word/Zotero convention): both comma
        // parts are bare tokens, so the repair pass re-merges them into one.
        assert_eq!(split_authors("Smith, John"), vec!["Smith, John"]);
        // Several "Last, First" authors chained by commas: each bare-token
        // pair re-merges independently -> two authors, not four fragments.
        assert_eq!(
            split_authors("Smith, John, Doe, Jane"),
            vec!["Smith, John", "Doe, Jane"]
        );
        // Single name, no separator at all.
        assert_eq!(split_authors("Alice Smith"), vec!["Alice Smith"]);
        // A single bare surname (no comma, no whitespace) stays one author —
        // there's no following token to (wrongly) pair it with.
        assert_eq!(split_authors("Smith"), vec!["Smith"]);
        // Stray separators only -> nothing real.
        assert_eq!(split_authors("; ; "), Vec::<String>::new());
        assert_eq!(split_authors(""), Vec::<String>::new());
    }

    #[test]
    fn identity_if_title_matches_gate() {
        let same = crate::test_support::meta("arxiv:1111.11111", 2);
        let same = PaperMetadata {
            title: "Yang-Baxter Integrability and Exceptional-Point Structure".into(),
            ..same
        };
        assert_eq!(
            identity_if_title_matches(
                "Yang-Baxter Integrability and Exceptional-Point Structure in Systems",
                same.clone(),
            ),
            Some(("arxiv:1111.11111".to_string(), 2))
        );

        // A citation match (same id-shaped text, unrelated paper) has an
        // unrelated title — must NOT be adopted as identity.
        let different = PaperMetadata {
            title: "Attention Is All You Need".into(),
            ..same
        };
        assert_eq!(
            identity_if_title_matches(
                "Yang-Baxter Integrability and Exceptional-Point Structure in Systems",
                different,
            ),
            None
        );
    }

    #[test]
    fn identity_candidate_is_at_most_one_arxiv_preferred() {
        // Both present: arXiv wins and the DOI is never considered, whether or
        // not verification would succeed — that is what makes "at most one
        // lookup" structural rather than a fall-through nobody must forget.
        let both = Extracted {
            title: Some("T".into()),
            authors: Some("A".into()),
            doi: Some("10.1234/x".into()),
            year: None,
            unreadable: false,
            ids: arxiv("2604.99999"),
        };
        assert!(
            matches!(identity_candidate(&both), IdentityCandidate::Id(s, "2604.99999") if s.name() == "arxiv")
        );

        let doi_only = Extracted {
            ids: Default::default(),
            ..both.clone()
        };
        assert!(
            matches!(identity_candidate(&doi_only), IdentityCandidate::Doi(doi) if doi == "10.1234/x")
        );

        let neither = Extracted {
            doi: None,
            ids: Default::default(),
            ..both
        };
        assert!(matches!(
            identity_candidate(&neither),
            IdentityCandidate::None
        ));
    }

    // The short-circuit end to end, through resolve_from_extracted directly
    // (not resolve_pdf_metadata / real pdfium) so a synthetic Extracted drives
    // it: title+authors sufficient, no arXiv id and no DOI, so enrich_external
    // and both verify_* fns are unreachable — provably zero-network. A DOI here
    // would make verify_doi_identity hit the network, so the plain-field case
    // lives in pdf_metadata_sufficiency_gate and the title bar in
    // identity_if_title_matches_gate.
    #[tokio::test]
    async fn short_circuit_resolves_from_pdf_metadata_with_no_network_signal() {
        let raw = Extracted {
            title: Some("A Real Title".into()),
            authors: Some("Alice Smith, Bob Jones".into()),
            doi: None,
            year: None,
            unreadable: false,
            ids: Default::default(),
        };
        let dir = tempfile::tempdir().unwrap();
        let (meta, ext) = resolve_from_extracted("local:x".into(), raw, &env(dir.path()), true)
            .await
            .unwrap();
        assert_eq!(ext, None);
        assert_eq!(meta.title, "A Real Title");
        assert_eq!(meta.authors, vec!["Alice Smith", "Bob Jones"]);
        assert_eq!(meta.doi, None);
        assert_eq!(meta.published, Utc::now().date_naive());
        assert_eq!(meta.summary, "", "short-circuit never carries an abstract");
        assert_eq!(meta.source_id, "local:x");
    }

    // `verify_identity: false` (the `pdf_import_verify_identity_enabled`
    // setting off) must skip the lookup even when a candidate arXiv id IS
    // present. A regression that ignored the flag, or applied it only when no
    // candidate exists, would make this test need the network; it does not.
    #[tokio::test]
    async fn verify_identity_false_skips_lookup_even_with_a_candidate_id() {
        let raw = Extracted {
            title: Some("A Real Title".into()),
            authors: Some("Alice Smith, Bob Jones".into()),
            doi: Some("10.1234/would-be-verified-if-enabled".into()),
            year: None,
            unreadable: false,
            ids: arxiv("2604.21547v1"),
        };
        let dir = tempfile::tempdir().unwrap();
        let (meta, ext) = resolve_from_extracted("local:x".into(), raw, &env(dir.path()), false)
            .await
            .unwrap();
        // No identity attached, despite a candidate arXiv id being present.
        assert_eq!(ext, None);
        // Fields still come straight from the PDF, same as the enabled case.
        assert_eq!(meta.title, "A Real Title");
        assert_eq!(meta.authors, vec!["Alice Smith", "Bob Jones"]);
        // The DOI text is still preserved as a plain field — the setting only
        // gates identity *verification*, not field extraction.
        assert_eq!(
            meta.doi.as_deref(),
            Some("10.1234/would-be-verified-if-enabled")
        );
    }

    // ---- partial-record builder ----

    // A PDF that opens but yields no arXiv id / DOI / title: enrich_external
    // short-circuits to None with zero network calls — the offline fallthrough.
    #[tokio::test]
    async fn resolve_partial_record_shape() {
        let dir = tempfile::tempdir().unwrap();
        let local_id = pdf_source_id(b"some pdf bytes");
        let (m, ext) =
            resolve_from_extracted(local_id, Extracted::default(), &env(dir.path()), true)
                .await
                .unwrap();
        assert_eq!(ext, None);
        assert_eq!(m.source.as_deref(), Some("pdf"));
        assert!(m.source_id.starts_with("local:"));
        // deterministic id == local:<sha256[:16]>
        assert_eq!(
            m.source_id,
            format!("local:{}", &hex(&sha256(b"some pdf bytes"))[..16])
        );
    }
}
