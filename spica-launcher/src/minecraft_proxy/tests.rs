use super::*;
use openssl::encrypt::Encrypter;
use openssl::pkey::PKey;
use openssl::rsa::Padding;
use std::io::BufRead;
use std::sync::atomic::{AtomicU64, Ordering};
use wire::{bytes, put_bytes};

const FIXTURE_SECRET: &str = "spica-isolated-purpur-fixture-secret";
const FIXTURE_NAME: &str = "ProxyFixture";
const FIXTURE_ID: [u8; 16] = [0x37; 16];
pub(super) static MERGED: AtomicU64 = AtomicU64::new(0);

#[tokio::test(flavor = "multi_thread")]
#[ignore = "isolated loopback proxy for the three-arm benchmark"]
async fn benchmark_proxy() {
    let port: u16 = std::env::var("SPICA_BENCH_BACKEND_PORT").unwrap().parse().unwrap();
    let listen: u16 = std::env::var("SPICA_BENCH_PROXY_PORT").unwrap().parse().unwrap();
    let delay = std::env::var("SPICA_BENCH_COALESCE_MS").unwrap().parse().unwrap();
    let config = ProxyConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], listen)),
        backend_port: port,
        movement_coalesce_ms: delay,
        ..ProxyConfig::default()
    };
    config.validate().unwrap();
    let listener = TcpListener::bind(config.listen).await.unwrap();
    let mut auth = Auth::new(FIXTURE_SECRET).unwrap();
    for index in 1..=20 {
        let mut id = [0x37; 16];
        id[6] = 0x47;
        id[8] = 0xa7;
        id[15] = index;
        auth = auth.with_fixture(&format!("ProxyBot{index:03}"), id);
    }
    let (stop, watch) = watch::channel(false);
    let proxy = launch(config, listener, auth, watch);
    println!("PROXY_BENCH_READY");
    tokio::task::spawn_blocking(|| {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            match line.as_str() {
                "snapshot" => println!("PROXY_BENCH_MERGED {}", MERGED.load(Ordering::Relaxed)),
                "stop" => break,
                _ => continue,
            }
        }
    }).await.unwrap();
    stop.send(true).unwrap();
    proxy.await.unwrap();
}

fn relative(x: i16, ground: u8) -> Vec<u8> {
    let mut packet = vec![0x2f, 17];
    packet.extend_from_slice(&x.to_be_bytes());
    packet.extend_from_slice(&[0; 4]);
    packet.push(ground);
    packet
}

#[test]
fn only_combines_compatible_movement_and_preserves_quantization() {
    let mut next = relative(12, 1);
    assert!(merge_movement(&relative(-4, 1), &mut next));
    assert_eq!(next, relative(8, 1));
    assert!(!merge_movement(&relative(-8, 1), &mut next));
    assert!(!merge_movement(&relative(1, 0), &mut next));
    assert!(!merge_movement(&relative(i16::MAX, 1), &mut next));
    assert!(!merge_movement(&[0x5d, 17, 0xff], &mut next));
    assert!(!merge_movement(&[0x4d, 17, 0], &mut [0x4d, 18, 1]));
    assert!(merge_movement(&[0x4d, 17, 0], &mut [0x4d, 17, 1]));
    assert_eq!(next, relative(8, 1));
}

async fn encrypted_peer(port: u16, workers: &Arc<Semaphore>) -> (Input, Output, [u8; 16]) {
    let (mut input, mut output) =
        split(TcpStream::connect(("127.0.0.1", port)).await.unwrap()).unwrap();
    let mut handshake = vec![0];
    write_varint(&mut handshake, PROTOCOL_VERSION_1_21_4);
    write_mc_string(&mut handshake, "localhost");
    handshake.extend_from_slice(&port.to_be_bytes());
    handshake.push(2);
    output.packet(handshake, None, workers).await.unwrap();
    let mut hello = vec![0];
    write_mc_string(&mut hello, FIXTURE_NAME);
    hello.extend_from_slice(&[0; 16]); // The forwarded UUID must come from the session profile.
    output.packet(hello, None, workers).await.unwrap();

    let challenge = required(&mut input, 1024, workers).await.unwrap();
    let mut body = challenge.as_slice();
    assert_eq!(number(&mut body).unwrap(), 1);
    assert!(string(&mut body, 20).unwrap().is_empty());
    let public = PKey::public_key_from_der(bytes(&mut body, 512).unwrap()).unwrap();
    let token = bytes(&mut body, 4).unwrap();
    assert_eq!(body, [1]);
    let mut rsa = Encrypter::new(&public).unwrap();
    rsa.set_rsa_padding(Padding::PKCS1).unwrap();
    let secret = [0xab; 16];
    let mut response = vec![1];
    for field in [&secret[..], token] {
        let mut encrypted = vec![0; rsa.encrypt_len(field).unwrap()];
        let len = rsa.encrypt(field, &mut encrypted).unwrap();
        put_bytes(&mut response, &encrypted[..len]);
    }
    output.packet(response, None, workers).await.unwrap();
    (input, output, secret)
}

#[tokio::test]
#[ignore = "requires a disposable loopback Purpur 1.21.4 server with modern forwarding"]
async fn purpur_fixture_online_transport() {
    let port = std::env::var("SPICA_TEST_PURPUR_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let workers = Arc::new(Semaphore::new(2));
    let proxy = Proxy {
        config: ProxyConfig {
            backend_port: port,
            ..ProxyConfig::default()
        },
        auth: Arc::new(
            Auth::new(FIXTURE_SECRET)
                .unwrap()
                .with_fixture(FIXTURE_NAME, FIXTURE_ID),
        ),
        logins: Semaphore::new(2),
        workers: workers.clone(),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await.unwrap();
        proxy.serve(stream, peer).await
    });
    timeout(Duration::from_secs(30), async {
        let (mut reader, mut writer, secret) = encrypted_peer(public, &workers).await;
        reader.cipher = Some(cipher(&secret, Mode::Decrypt).unwrap());
        writer.cipher = Some(cipher(&secret, Mode::Encrypt).unwrap());
        let compression = required(&mut reader, 64, &workers).await.unwrap();
        let mut fields = compression.as_slice();
        assert_eq!(number(&mut fields).unwrap(), 3);
        let threshold = Some(number(&mut fields).unwrap() as usize);
        assert_eq!(threshold, Some(256));
        let success = reader
            .packet(MAX_FRAME, threshold, &workers)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(success[0], 2);
        assert_eq!(success[1..17], FIXTURE_ID);
        writer.packet(vec![3], threshold, &workers).await.unwrap();

        let mut info = vec![0];
        write_mc_string(&mut info, "en_us");
        info.extend_from_slice(&[4, 0, 1, 0x7f, 1, 0, 1, 0]);
        writer.packet(info, threshold, &workers).await.unwrap();
        loop {
            let packet = reader
                .packet(MAX_FRAME, threshold, &workers)
                .await
                .unwrap()
                .unwrap();
            let mut body = packet.as_slice();
            match number(&mut body).unwrap() {
                2 => panic!("Purpur disconnected in Configuration"),
                3 => {
                    writer.packet(vec![3], threshold, &workers).await.unwrap();
                    break;
                }
                4 | 5 => {
                    let mut reply = vec![packet[0]];
                    reply.extend_from_slice(body);
                    writer.packet(reply, threshold, &workers).await.unwrap();
                }
                0x0e => writer
                    .packet(vec![7, 0], threshold, &workers)
                    .await
                    .unwrap(),
                _ => continue,
            }
        }
        loop {
            let packet = reader
                .packet(MAX_FRAME, threshold, &workers)
                .await
                .unwrap()
                .unwrap();
            let mut fields = packet.as_slice();
            if number(&mut fields).unwrap() == 0x42 {
                let mut response = vec![0];
                write_varint(&mut response, number(&mut fields).unwrap());
                writer.packet(response, threshold, &workers).await.unwrap();
                break;
            }
        }
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
