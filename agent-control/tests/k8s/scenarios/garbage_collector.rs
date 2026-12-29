use std::time::Duration;

use kube::Api;
use newrelic_agent_control::{
    agent_control::agent_id::AgentID,
    agent_type::agent_type_id::AgentTypeID,
    k8s::{annotations::Annotations, labels::Labels},
};
use tempfile::tempdir;

use crate::{
    common::{
        retry::retry,
        runtime::{block_on, tokio_runtime},
    },
    k8s::tools::{
        agent_control::{start_agent_control, wait_until_agent_control_with_opamp_is_started},
        config::K8sAgentControlConfigBuilder,
        custom_agent_type::K8sCustomAgentTypeBuilder,
        k8s_env::K8sEnv,
        test_crd::{Foo, create_foo_cr},
    },
};
use fake_opamp_server::FakeServer;

#[test]
#[ignore = "needs k8s cluster"]
/// Tests that resources that already exist in the cluster of agents that are no longer active are removed.
fn k8s_garbage_collector_triggers_on_ac_startup() {
    let mut k8s = block_on(K8sEnv::new());
    let test_ns = block_on(k8s.test_namespace());

    // Creates CRs labeled for two agents.
    let removed_agent_id = "removed";
    block_on(create_foo_cr(
        k8s.client.clone(),
        &test_ns,
        removed_agent_id,
        Some(Labels::new(&AgentID::try_from(removed_agent_id.to_string()).unwrap()).get()),
        Some(
            Annotations::new_sub_agent_owned_with_type(
                &"newrelic/com.newrelic.removed:0.0.1"
                    .parse::<AgentTypeID>()
                    .unwrap(),
            )
            .get(),
        ),
    ));

    // start Agent Control, so the objects above should be removed by the GC.
    let tmp_dir = tempdir().expect("failed to create local temp dir");
    let server = FakeServer::start(tokio_runtime().handle());

    K8sAgentControlConfigBuilder::new(&test_ns)
        .with_fleet(server.endpoint(), server.jwks_endpoint())
        .with_cr_type_meta("  - apiVersion: newrelic.com/v1\n    kind: Foo")
        .write(k8s.client.clone(), tmp_dir.path());

    K8sCustomAgentTypeBuilder::default().write(tmp_dir.path());
    let _sa = start_agent_control(k8s.client.clone(), &test_ns, tmp_dir.path());
    wait_until_agent_control_with_opamp_is_started(k8s.client.clone(), test_ns.as_str());

    let api: Api<Foo> = Api::namespaced(k8s.client.clone(), &test_ns);
    retry(30, Duration::from_secs(1), || {
        if block_on(api.get(removed_agent_id)).is_ok() {
            return Err("agent should have been removed".into());
        }
        Ok(())
    });
}
