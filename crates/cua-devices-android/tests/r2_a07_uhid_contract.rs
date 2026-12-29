#![cfg(feature = "scrcpy-v4")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_devices_android::error::AndroidError;
use cua_devices_android::scrcpy::protocol::{
    ControlMsgType, PACKET_FLAG_SESSION, ScrcpyLaunchConfig,
};
use cua_devices_android::scrcpy::session::ScrcpyV4Session;
use cua_devices_android::scrcpy::uhid::{UhidDescriptorVersion, UhidState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

async fn spawn_mock_scrcpy_uhid_server() -> (std::net::SocketAddr, Arc<Mutex<Vec<Vec<u8>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let recorded = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let rec_bg = Arc::clone(&recorded);

    tokio::spawn(async move {
        let Ok((mut video_stream, _)) = listener.accept().await else {
            return;
        };
        let _ = video_stream.set_nodelay(true);
        let _ = video_stream.write_all(&[0x00]).await;

        let Ok((mut ctrl_stream, _)) = listener.accept().await else {
            return;
        };
        let _ = ctrl_stream.set_nodelay(true);

        let mut hdr = vec![0u8; 68];
        hdr[..7].copy_from_slice(b"MockA07");
        hdr[64..68].copy_from_slice(b"h264");
        let _ = video_stream.write_all(&hdr).await;

        let mut sess = [0u8; 12];
        sess[0..8].copy_from_slice(&(PACKET_FLAG_SESSION | 1080u64).to_be_bytes());
        sess[8..12].copy_from_slice(&2400u32.to_be_bytes());
        let _ = video_stream.write_all(&sess).await;

        let mut buf = [0u8; 4096];
        while let Ok(n) = ctrl_stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            rec_bg.lock().unwrap().push(buf[..n].to_vec());
        }
    });

    (addr, recorded)
}

#[tokio::test]
async fn r2_a07_confirm_uhid_touch_mapped_rejects_none_and_blank_kernel_node() {
    let (addr, recorded) = spawn_mock_scrcpy_uhid_server().await;
    let sess = ScrcpyV4Session::connect_dual_socket_tcp(
        "UHID_A07",
        addr,
        ScrcpyLaunchConfig::active_control(),
        Duration::from_secs(3),
        CancellationToken::new(),
    )
    .await
    .expect("connect mock scrcpy");

    let ctrl = sess.control().expect("active control handle");
    let creating = ctrl
        .ensure_uhid_touch_registered(UhidDescriptorVersion::Baseline8B)
        .expect("create UHID baseline");
    assert_eq!(
        creating,
        UhidState::Creating {
            descriptor: UhidDescriptorVersion::Baseline8B,
        }
    );

    // 1. kernel_node = None MUST be rejected and MUST NOT promote state to Mapped.
    let err_none = ctrl
        .confirm_uhid_touch_mapped(UhidDescriptorVersion::Baseline8B, None, 0)
        .expect_err("confirm_uhid_touch_mapped(None) must fail");
    assert!(
        matches!(err_none, AndroidError::InvalidArguments(_)),
        "expected InvalidArguments for None kernel_node, got {err_none:?}"
    );
    assert_eq!(ctrl.uhid_state(), creating);

    // 2. Blank kernel_node MUST also be rejected and leave state in Creating.
    let err_blank = ctrl
        .confirm_uhid_touch_mapped(UhidDescriptorVersion::Baseline8B, Some("   ".to_owned()), 0)
        .expect_err("confirm_uhid_touch_mapped(blank) must fail");
    assert!(
        matches!(err_blank, AndroidError::InvalidArguments(_)),
        "expected InvalidArguments for blank kernel_node, got {err_blank:?}"
    );
    assert_eq!(ctrl.uhid_state(), creating);

    // 3. Touch injection MUST still be blocked while unmapped.
    let touch_err = ctrl
        .send_uhid_touch_8b(true, 1, 500, 500)
        .expect_err("send_uhid_touch_8b must remain blocked while UHID is not Mapped");
    assert!(matches!(touch_err, AndroidError::Protocol(_)));

    // 4. Positive branch: verified kernel_node promotes Creating -> Mapped and allows touch + shutdown teardown.
    let mapped = ctrl
        .confirm_uhid_touch_mapped(
            UhidDescriptorVersion::Baseline8B,
            Some("/dev/input/event12".to_owned()),
            0,
        )
        .expect("verified kernel_node must promote to Mapped");
    assert_eq!(
        mapped,
        UhidState::Mapped {
            descriptor: UhidDescriptorVersion::Baseline8B,
            device_id: 4,
            kernel_node: Some("/dev/input/event12".to_owned()),
            display_id: 0,
        }
    );

    ctrl.send_uhid_touch_8b(true, 1, 16384, 16384)
        .expect("mapped UHID touch down");
    sess.shutdown().await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let flat: Vec<u8> = recorded
        .lock()
        .unwrap()
        .iter()
        .flat_map(|c| c.iter().copied())
        .collect();
    assert!(
        flat.windows(3)
            .any(|w| w == [ControlMsgType::UhidDestroy as u8, 0, 4]),
        "shutdown must flush UHID_DESTROY [14, 0, 4] onto TCP wire, bytes={flat:?}"
    );
}
