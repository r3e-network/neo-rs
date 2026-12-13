use super::*;

#[tokio::test]
async fn resolve_seed_endpoints_delegates_to_standard_socket_parser() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
    node.set_seed_list([
        " [::1]:20333 ".to_string(),
        "127.0.0.1".to_string(),
        String::new(),
        "  ".to_string(),
    ]);

    let actor = LocalNodeActor::new(node);
    let endpoints = actor.resolve_seed_endpoints().await;

    assert_eq!(endpoints, vec!["[::1]:20333".parse().unwrap()]);
}

#[tokio::test]
async fn stop_background_tasks_cancels_tracked_background_tasks() {
    let settings = Arc::new(ProtocolSettings::default());
    let node = Arc::new(LocalNode::new(settings, 10333, "/agent".to_string()));
    let mut actor = LocalNodeActor::new(node);

    actor.spawn_background(async {
        std::future::pending::<()>().await;
    });

    tokio::time::timeout(Duration::from_millis(200), actor.stop_background_tasks())
        .await
        .expect("tracked background task did not stop promptly");
    assert!(actor.task_cancellation.is_cancelled());
}
