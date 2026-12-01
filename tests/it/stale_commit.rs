use vitral::client::LiveState;
use serde_json::json;

#[test]
fn cliente_drops_commit_viejo() {
    let mut state = LiveState::new();
    assert!(state.apply("c1", 4, json!({"title": "new"})));
    assert!(!state.apply("c1", 3, json!({"title": "old"})));
    let visible = state.get("c1").unwrap();
    assert_eq!(visible.commit, 4);
    assert_eq!(visible.result, json!({"title": "new"}));
    assert!(!state.apply("c1", 4, json!({"title": "same"})));
    assert_eq!(state.get("c1").unwrap().result["title"], "new");
}
