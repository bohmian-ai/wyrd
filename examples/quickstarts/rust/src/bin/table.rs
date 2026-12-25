//! Register a Bifrost table, write one ticket, and read that ticket back.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use wyrd_ai::bifrost::{BifrostOptions, Correlation, QueryParam, TableConfig};
use wyrd_ai::{Bifrost, serde_json};

/// Registers `demo_tickets`, inserts and flushes one new ticket, and retries
/// only the read until that ticket is visible.
///
/// # Errors
///
/// Returns a refused registration, write, or query, a failed flush, or an
/// error naming the ticket when it is still not visible after 30 seconds.
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Create a table
    /// One support ticket, and the columns of its table.
    #[derive(Debug, Serialize, Deserialize, JsonSchema)]
    struct Ticket {
        ticket_id: String,
        resolved: bool,
    }

    let table = TableConfig::from_model::<Ticket>("bifrost.datasets.demo_tickets")?;
    let db = Bifrost::connect(BifrostOptions {
        table: Some(table),
        ..BifrostOptions::default()
    })
    .await?;
    println!("{:?}", db.register().await?);

    // 2. Write one row
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let ticket = Ticket {
        ticket_id: format!("T-{}", now.as_nanos()),
        resolved: true,
    };
    db.insert(serde_json::to_vec(&ticket)?, Correlation::default())?;
    db.flush().await?;

    // 3. Read it back
    let query =
        "SELECT ticket_id, resolved FROM bifrost.datasets.demo_tickets WHERE ticket_id = $1";
    let id = [QueryParam::String(ticket.ticket_id.clone())];
    let mut rows: Vec<Ticket> = db.sql_as(query, &id).await?;
    for _ in 0..30 {
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        rows = db.sql_as(query, &id).await?;
    }
    db.shutdown().await?;
    if rows.is_empty() {
        return Err(format!("{} is not visible yet", ticket.ticket_id).into());
    }
    println!("{rows:?}");
    Ok(())
}
