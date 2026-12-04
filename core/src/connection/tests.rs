use super::*;

fn input(runtime: Arc<Runtime>) -> ConnectionInput {
    ConnectionInput {
        host_id: "host".into(),
        device_id: "device".into(),
        settings: MqttSettings::parse("mqtt://127.0.0.1:1883").unwrap(),
        token: "test".into(),
        cloud_session: None,
        runtime,
        diagnostics: Arc::new(Diagnostics::default()),
        queue_bytes: 64 * 1024,
    }
}

#[tokio::test]
async fn connection_task_does_not_own_the_connection() {
    let (global, _) = broadcast::channel(8);
    let connection = HostConnection::start(input(Arc::new(Runtime::new())), global);
    let weak = Arc::downgrade(&connection);
    drop(connection);
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn disconnect_updates_runtime_during_connect_and_reconnect() {
    let connections = HostConnections::new();
    let runtime = Arc::new(Runtime::new());
    let connection = connections.connect(input(runtime.clone()));
    assert_eq!(runtime.state("host"), ConnectionState::Connecting);

    connections.disconnect("host");

    assert!(!connection.is_running());
    assert_eq!(connection.snapshot().state, ConnectionState::Disconnected);
    assert_eq!(runtime.state("host"), ConnectionState::Disconnected);

    let connection = connections.connect(input(runtime.clone()));
    connection.set_state(ConnectionState::Connected);
    connection.set_state(ConnectionState::Reconnecting);

    drop(connections);

    assert!(!connection.is_running());
    assert_eq!(connection.snapshot().state, ConnectionState::Disconnected);
    assert_eq!(runtime.state("host"), ConnectionState::Disconnected);
}
