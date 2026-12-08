pub mod media;
pub mod result;
pub mod tags;

pub use media::*;
pub use result::*;

/// Split a ranked candidate list into `(primary, backups)`, discarding blank
/// entries so callers never need to guard empty lists manually.
fn split_url_candidates(urls: Vec<String>) -> Option<(String, Vec<String>)> {
    let mut iter = urls.into_iter().filter(|url| !url.trim().is_empty());
    let primary = iter.next()?;
    Some((primary, iter.collect()))
}

/// Recombine a primary URL and its backups into a non-blank candidate list.
fn merge_url_candidates(primary: Option<&String>, backups: &[String]) -> Vec<String> {
    primary
        .into_iter()
        .chain(backups.iter())
        .filter(|url| !url.trim().is_empty())
        .cloned()
        .collect()
}
