// Execute the same semantic checks as cargo-fuzz without requiring nightly or a campaign.
#[path = "corpus_fuzz/cache.rs"]
mod cache;
#[path = "corpus_fuzz/structured.rs"]
mod structured;
