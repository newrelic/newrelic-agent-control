//! Reads what Agent Control reported to the fake OpAMP server.
use fake_opamp_server::{FakeServer, InstanceID};
use opamp_client::opamp::proto::{AgentToServer, RemoteConfigStatuses};

/// Number of messages reporting the given remote config status.
pub fn count_status(messages: &[AgentToServer], status: RemoteConfigStatuses) -> usize {
    messages
        .iter()
        .filter(|message| {
            message
                .remote_config_status
                .as_ref()
                .is_some_and(|reported| reported.status == status as i32)
        })
        .count()
}

/// Hash of the remote config in the most recent message reporting it as applied.
pub fn latest_applied_hash(messages: &[AgentToServer]) -> Option<Vec<u8>> {
    messages.iter().rev().find_map(|message| {
        let reported = message.remote_config_status.as_ref()?;
        (reported.status == RemoteConfigStatuses::Applied as i32)
            .then(|| reported.last_remote_config_hash.clone())
    })
}

pub fn applied_hash(server: &FakeServer, instance: &InstanceID) -> Option<Vec<u8>> {
    latest_applied_hash(&server.get_messages(instance.clone()))
}

pub fn failed_count(server: &FakeServer, instance: &InstanceID) -> usize {
    count_status(
        &server.get_messages(instance.clone()),
        RemoteConfigStatuses::Failed,
    )
}

/// OpAMP instance of the sub-agent with the given agent id, once it has connected.
pub fn sub_agent_instance(server: &FakeServer, agent_id: &str) -> Option<InstanceID> {
    server
        .find_agents_with_identifying_attr("supervisor.key", agent_id)
        .into_iter()
        .next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opamp_client::opamp::proto::RemoteConfigStatus;

    fn message(status: Option<RemoteConfigStatuses>) -> AgentToServer {
        AgentToServer {
            remote_config_status: status.map(|status| RemoteConfigStatus {
                status: status as i32,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn count_status_counts_only_the_requested_status() {
        let messages = [
            message(Some(RemoteConfigStatuses::Applied)),
            message(Some(RemoteConfigStatuses::Failed)),
            message(Some(RemoteConfigStatuses::Applied)),
            message(None),
        ];
        assert_eq!(count_status(&messages, RemoteConfigStatuses::Applied), 2);
        assert_eq!(count_status(&messages, RemoteConfigStatuses::Failed), 1);
    }

    fn message_with_hash(status: RemoteConfigStatuses, hash: &[u8]) -> AgentToServer {
        AgentToServer {
            remote_config_status: Some(RemoteConfigStatus {
                status: status as i32,
                last_remote_config_hash: hash.to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn latest_applied_hash_is_the_hash_of_the_last_applied_report() {
        let messages = [
            message_with_hash(RemoteConfigStatuses::Applied, b"one"),
            message_with_hash(RemoteConfigStatuses::Applied, b"two"),
            message_with_hash(RemoteConfigStatuses::Failed, b"bad"),
            message(None),
        ];
        assert_eq!(latest_applied_hash(&messages), Some(b"two".to_vec()));
    }

    #[test]
    fn latest_applied_hash_of_nothing_applied_is_none() {
        let messages = [message_with_hash(RemoteConfigStatuses::Failed, b"bad")];
        assert_eq!(latest_applied_hash(&messages), None);
        assert_eq!(latest_applied_hash(&[]), None);
    }

    #[test]
    fn count_status_of_no_messages_is_zero() {
        assert_eq!(count_status(&[], RemoteConfigStatuses::Applied), 0);
    }
}
