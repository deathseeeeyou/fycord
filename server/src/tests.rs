use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::TcpStream,
    time::{Duration, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message as WsMessage,
};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Fixture {
    state: AppState,
    sockets: Vec<Socket>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        let db = Connection::open_in_memory().unwrap();
        init_db(&db);
        // Two servers, two members of server 1, and an unrelated member of server 2.
        db.execute_batch(
            "
            INSERT INTO users (id, username, nickname, handle, password_hash, created_at) VALUES
                (1, 'alice', 'Alice', 'alice', 'unused', 0),
                (2, 'bob', 'Bob', 'bob', 'unused', 0),
                (3, 'mallory', 'Mallory', 'mallory', 'unused', 0);
            INSERT INTO sessions VALUES ('alice-token', 1), ('bob-token', 2), ('mallory-token', 3);
            INSERT INTO servers VALUES (1, 'First', 1, 0), (2, 'Other', 3, 0);
            INSERT INTO channels VALUES (1, 1, 'general', 0), (2, 2, 'private', 0);
            INSERT INTO server_members VALUES (1, 1), (1, 2), (2, 3);
        ",
        )
        .unwrap();
        let (tx, _) = broadcast::channel(256);
        let state = AppState {
            db: Arc::new(Mutex::new(db)),
            tx,
            online: Arc::new(Mutex::new(HashMap::new())),
        };
        let app = Router::new()
            .route("/ws", get(ws_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut sockets = Vec::new();
        // Multiple sockets per participant must all receive the same event.
        for token in [
            "alice-token",
            "alice-token",
            "bob-token",
            "bob-token",
            "mallory-token",
        ] {
            let (mut socket, _) = connect_async(format!("ws://{address}/ws?token={token}"))
                .await
                .unwrap();
            assert_eq!(next_event(&mut socket).await["type"], "presence");
            sockets.push(socket);
        }
        Self {
            state,
            sockets,
            task,
        }
    }

    async fn assert_delivery(
        &mut self,
        sender: usize,
        command: Value,
        kind: &str,
        recipients: &[usize],
    ) {
        self.sockets[sender]
            .send(WsMessage::Text(command.to_string()))
            .await
            .unwrap();
        let sent = loop {
            let event = next_event(&mut self.sockets[sender]).await;
            if event["type"] == kind {
                break event;
            }
        };
        assert_eq!(sent["message"]["text"], command["text"]);
        // A marker after the sender echo proves every earlier queued event was drained;
        // negative assertions do not depend on an arbitrary sleep/quiet interval.
        push(&self.state, json!({ "type": "test_barrier" }));
        for (index, socket) in self.sockets.iter_mut().enumerate() {
            let mut received = if index == sender {
                vec![sent.clone()]
            } else {
                Vec::new()
            };
            loop {
                let event = next_event(socket).await;
                if event["type"] == "test_barrier" {
                    break;
                }
                if event["type"] == kind {
                    received.push(event);
                }
            }
            let expected = if recipients.contains(&index) {
                vec![sent.clone()]
            } else {
                Vec::new()
            };
            assert_eq!(received, expected, "{kind} routing for socket {index}");
        }
    }
}

async fn next_event(socket: &mut Socket) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            match socket
                .next()
                .await
                .expect("socket closed")
                .expect("websocket error")
            {
                WsMessage::Text(raw) => return serde_json::from_str(&raw).unwrap(),
                WsMessage::Close(_) => panic!("socket closed"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for event")
}

#[tokio::test]
async fn dm_routing_only_sender_and_receiver_sockets() {
    let mut fixture = Fixture::new().await;
    fixture
        .assert_delivery(
            0,
            json!({"type":"dm_send", "receiver":"bob", "text":"private"}),
            "dm",
            &[0, 1, 2, 3],
        )
        .await;
    fixture
        .assert_delivery(
            2,
            json!({"type":"dm_send", "receiver":"alice", "text":"reply"}),
            "dm",
            &[0, 1, 2, 3],
        )
        .await;
    fixture
        .assert_delivery(
            0,
            json!({"type":"dm_send", "receiver":"alice", "text":"self"}),
            "dm",
            &[0, 1],
        )
        .await;
}

#[tokio::test]
async fn channel_routing_only_current_server_members() {
    let mut fixture = Fixture::new().await;
    fixture
        .assert_delivery(
            0,
            json!({"type":"send", "channel":1, "text":"first server"}),
            "message",
            &[0, 1, 2, 3],
        )
        .await;
    fixture
        .assert_delivery(
            4,
            json!({"type":"send", "channel":2, "text":"other server"}),
            "message",
            &[4],
        )
        .await;
    fixture
        .state
        .db
        .lock()
        .unwrap()
        .execute(
            "DELETE FROM server_members WHERE server_id = 1 AND user_id = 2",
            [],
        )
        .unwrap();
    fixture
        .assert_delivery(
            0,
            json!({"type":"send", "channel":1, "text":"after leaving"}),
            "message",
            &[0, 1],
        )
        .await;
}
