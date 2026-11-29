use anyhow::Result;

use super::{Finding, Sources};

pub fn detect(_sources: &Sources<'_>) -> Result<Vec<Finding>> {
    Ok(Vec::new())
}
