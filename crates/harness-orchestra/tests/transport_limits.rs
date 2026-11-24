//! M7 review: a transport peer cannot make the reader buffer without bound; an over-long Hello is an error.

use harness_orchestra::transport::{Channel, MAX_FRAME};
use harness_protocol::{Hello, PeerKind};
use tokio::io::AsyncWriteExt as _;

#[tokio::test]
async fn an_endless_line_is_refused_not_buffered() {
    let (ours, theirs) = tokio::io::duplex(64 * 1024);
    let (our_read, our_write) = tokio::io::split(ours);
    let (_their_read, mut their_write) = tokio::io::split(theirs);
    let flood = tokio::spawn(async move {
        let chunk = vec![b'x'; 64 * 1024];
        let mut sent = 0;
        while sent <= MAX_FRAME + chunk.len() {
            if their_write.write_all(&chunk).await.is_err() {
                break;
            }
            sent += chunk.len();
        }
    });
    let result = Channel::handshake(our_read, our_write, Hello::new(PeerKind::Runner, "here", [0; 16])).await;
    assert!(result.is_err(), "an over-long first line fails the handshake");
    flood.abort();
}
