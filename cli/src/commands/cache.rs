use anyhow::{Context, Result};

use crate::{
    args::{CacheCommand, CacheOptions},
    cache::Cache,
};

pub fn run(options: CacheOptions) -> Result<()> {
    let CacheOptions { cache, command } = options;

    let cache = Cache::get(&cache)?;

    match command {
        CacheCommand::ListLedger => {
            let ledger = cache.open_ledger()?;
            let records = ledger.list().context("Failed to list ledger records")?;
            let max_category_length = records.iter().map(|(cat, ..)| cat.len()).max().unwrap_or(0).max(8);
            println!(
                "{:<cat_width$} {:<32} {:<32}",
                "category",
                "input_hash",
                "effective_hash",
                cat_width = max_category_length
            );
            println!("{}", "-".repeat(max_category_length + 66));
            for (category, hash, effective_hash) in records {
                println!(
                    "{:<cat_width$} {:<32x} {:<32x}",
                    category,
                    hash,
                    effective_hash,
                    cat_width = max_category_length
                );
            }
        }
    }

    Ok(())
}
