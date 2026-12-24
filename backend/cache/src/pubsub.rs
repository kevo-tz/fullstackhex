//! Redis pub/sub helpers.
//!
//! Provides publish and subscribe functionality for inter-process communication.

use super::{CacheError, RedisClient};
use fred::clients::SubscriberClient;
use fred::prelude::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{OnceCell, broadcast};

/// A message received from a Redis channel.
#[derive(Debug, Clone)]
pub struct PubSubMessage {
    pub channel: String,
    pub payload: String,
}

/// The channels this process listens to, by full channel name.
///
/// Each channel has one Redis connection and one background task, shared by all
/// receivers of that channel. A cell stays empty when connecting fails, so the
/// next [`RedisClient::subscribe`] tries again.
#[derive(Default)]
pub(crate) struct Subscriptions {
    channels: Mutex<HashMap<String, Arc<OnceCell<broadcast::Sender<PubSubMessage>>>>>,
}

/// Connect a dedicated subscriber client to `full_channel` and forward its
/// messages in a background task that lives as long as the process.
async fn connect_subscriber(
    client: &Client,
    full_channel: &str,
) -> Result<broadcast::Sender<PubSubMessage>, CacheError> {
    let subscriber = SubscriberClient::new(
        client.client_config(),
        Some(client.perf_config()),
        Some(client.connection_config().clone()),
        client.client_reconnect_policy(),
    );
    subscriber.init().await?;
    let mut message_rx = subscriber.message_rx();
    // Subscribes again whenever the connection was lost and restored.
    let resubscriber = subscriber.manage_subscriptions();
    if let Err(e) = subscriber.subscribe(full_channel).await {
        resubscriber.abort();
        let _ = subscriber.quit().await;
        return Err(e.into());
    }

    let (tx, _) = broadcast::channel(256);
    let sender = tx.clone();
    tokio::spawn(async move {
        // Owned by the task: dropping the client would end the subscription.
        let _subscriber = subscriber;
        loop {
            let message = match message_rx.recv().await {
                Ok(message) => message,
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    tracing::warn!(count, "pubsub burst — messages dropped");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            // Skip messages that are not text.
            let Some(payload) = message.value.as_str_lossy() else {
                continue;
            };
            // An error only means that nobody is listening right now.
            let _ = tx.send(PubSubMessage {
                channel: message.channel.to_string(),
                payload: payload.into_owned(),
            });
        }
        tracing::warn!("pubsub subscriber stopped");
    });
    Ok(sender)
}

impl RedisClient {
    /// Publish a message to a channel.
    pub async fn publish(&self, channel: &str, message: &str) -> Result<(), CacheError> {
        let full_channel = self.make_key("pubsub", channel);
        self.client
            .publish::<(), _, _>(&full_channel, message)
            .await
            .map_err(CacheError::CommandFailed)?;
        Ok(())
    }

    /// Subscribe to a channel and return messages as a broadcast receiver.
    ///
    /// The first call for a channel opens one dedicated Redis connection; later
    /// calls for the same channel share it.
    pub async fn subscribe(
        &self,
        channel: &str,
    ) -> Result<broadcast::Receiver<PubSubMessage>, CacheError> {
        let full_channel = self.make_key("pubsub", channel);
        let cell = {
            let mut channels = self
                .subscriptions
                .channels
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            channels.entry(full_channel.clone()).or_default().clone()
        };
        let sender = cell
            .get_or_try_init(|| connect_subscriber(&self.client, &full_channel))
            .await?;
        Ok(sender.subscribe())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_util::TEST_NAMESPACE;

    #[tokio::test]
    async fn integration_publish_subscribe_roundtrip() {
        let Some(client) = super::super::test_util::test_client(
            &super::super::test_util::require_redis_url(),
            TEST_NAMESPACE,
        )
        .await
        else {
            return;
        };
        let mut rx = client.subscribe("test-channel").await.unwrap();
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        client
            .publish("test-channel", "hello pubsub")
            .await
            .unwrap();
        let msg = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for message")
            .expect("receive error");
        assert!(msg.channel.ends_with("test-channel"));
        assert_eq!(msg.payload, "hello pubsub");
    }

    #[tokio::test]
    async fn integration_publish_multiple_messages() {
        let Some(client) = super::super::test_util::test_client(
            &super::super::test_util::require_redis_url(),
            TEST_NAMESPACE,
        )
        .await
        else {
            return;
        };
        let mut rx = client.subscribe("multi-channel").await.unwrap();
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
        client.publish("multi-channel", "msg1").await.unwrap();
        client.publish("multi-channel", "msg2").await.unwrap();
        let msg1 = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout msg1")
            .expect("receive error");
        assert_eq!(msg1.payload, "msg1");
        let msg2 = tokio::time::timeout(tokio::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout msg2")
            .expect("receive error");
        assert_eq!(msg2.payload, "msg2");
    }

    async fn next(rx: &mut tokio::sync::broadcast::Receiver<super::PubSubMessage>) -> String {
        tokio::time::timeout(tokio::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("timeout waiting for message")
            .expect("receive error")
            .payload
    }

    #[tokio::test]
    async fn integration_channels_do_not_mix() {
        let url = super::super::test_util::require_redis_url();
        let Some(client) = super::super::test_util::test_client(&url, "test-mix").await else {
            return;
        };
        let mut first = client.subscribe("first").await.unwrap();
        let mut second = client.subscribe("second").await.unwrap();
        client.publish("first", "for first").await.unwrap();
        client.publish("second", "for second").await.unwrap();
        assert_eq!(next(&mut first).await, "for first");
        assert_eq!(next(&mut second).await, "for second");
    }

    #[tokio::test]
    async fn integration_subscription_survives_bursts_and_reconnects() {
        use fred::prelude::*;
        let url = super::super::test_util::require_redis_url();
        let Some(client) = super::super::test_util::test_client(&url, "test-burst").await else {
            return;
        };
        let mut rx = client.subscribe("events").await.unwrap();
        // More messages at once than the library's own buffer holds. The test
        // runtime has one thread, so the forwarder falls behind.
        let script = "for i = 1, 500 do redis.call('PUBLISH', KEYS[1], i) end";
        let key = client.make_key("pubsub", "events");
        let _: Value = client.client().eval(script, key, ()).await.unwrap();
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        let mut rx_after = client.subscribe("events").await.unwrap();
        client.publish("events", "after burst").await.unwrap();
        assert_eq!(next(&mut rx_after).await, "after burst");
        drop(rx_after);

        // Redis drops the subscriber connection (restart, network).
        let killed: i64 = client
            .client()
            .custom(
                fred::types::CustomCommand::new_static("CLIENT", None, false),
                vec!["KILL", "TYPE", "pubsub"],
            )
            .await
            .unwrap();
        assert!(killed >= 1);
        rx = rx.resubscribe();
        for _ in 0..50 {
            client.publish("events", "after reconnect").await.unwrap();
            let wait = tokio::time::Duration::from_millis(100);
            if let Ok(msg) = tokio::time::timeout(wait, rx.recv()).await {
                assert_eq!(msg.unwrap().payload, "after reconnect");
                return;
            }
        }
        panic!("no messages after the subscriber reconnected");
    }
}
