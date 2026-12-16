//! One notification listener heard on several channels over one
//! connection.

use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use wyrd_dev_fixtures::pg::PgFixture;

/// A listener on two channels reports going live once and hands each
/// committed notification to its caller with the channel it arrived on.
///
/// # Panics
/// Panics when the fixture or a notification fails, or a notification is
/// not delivered with its channel within ten seconds.
#[tokio::test]
async fn one_listener_hears_every_channel() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let postgres = fixture.wyrd_postgres().clone();
    let listener = postgres
        .listener("wyrd_listener_a")
        .with_channel("wyrd_listener_b");
    let shutdown = CancellationToken::new();
    let (live, heard) = (Notify::new(), Notify::new());
    let received = Mutex::new(Vec::new());
    let watch = listener.watch_channels(
        shutdown.clone(),
        |up| {
            if up {
                live.notify_one();
            }
        },
        |channel, payload| {
            received
                .lock()
                .expect("received lock")
                .push((channel.to_owned(), payload.to_owned()));
            heard.notify_one();
        },
    );
    let run = async {
        live.notified().await;
        for (channel, payload) in [("wyrd_listener_a", "1"), ("wyrd_listener_b", "2")] {
            sqlx::query("SELECT pg_notify($1, $2)")
                .bind(channel)
                .bind(payload)
                .execute(fixture.app_pool())
                .await
                .expect("notifies");
        }
        while received.lock().expect("received lock").len() < 2 {
            heard.notified().await;
        }
    };
    tokio::select! {
        () = watch => panic!("the listener stopped"),
        result = tokio::time::timeout(Duration::from_secs(10), run) => {
            result.expect("both channels are heard");
        }
    }
    shutdown.cancel();
    assert_eq!(
        *received.lock().expect("received lock"),
        [
            ("wyrd_listener_a".to_owned(), "1".to_owned()),
            ("wyrd_listener_b".to_owned(), "2".to_owned())
        ]
    );
}
