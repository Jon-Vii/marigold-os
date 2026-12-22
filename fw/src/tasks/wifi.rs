//! The Wi-Fi session task behind the Wireless screen.
//!
//! Parked until the app sends `SyncCommand::Start` or
//! `SyncCommand::StartHotspot`. The session is one-way by design: it asks the
//! display task to loan the reader's scratch memory as radio heap, then either:
//! - joins the saved network in STA mode and serves the browser shelf + mDNS
//!   (`marigold.local`), or
//! - opens the device's own `XTEINK-X4` / `XTEINK-X3` hotspot at `192.168.4.1`
//!   with captive DHCP, DNS, mDNS, and the unified Shelf + Wi-Fi Setup portal
//!   (both onboarding and travel / AP-Direct transfer mode).
//!
//! The only path back to reading is the software reset on `SyncCommand::Exit`.

use crate::sync_mem::{self, SyncLoan};
use crate::upload::{
    upload_firmware_short_alias, upload_font_short_alias, upload_short_alias,
    valid_book_short_name, valid_firmware_short_name, valid_font_short_name,
    wireless_epub_filename, wireless_firmware_filename, wireless_font_filename, UploadBegin,
    UploadChunk, UploadStatus,
};
use crate::{
    PowerEvent, StorageCommand, SyncCommand, SyncEvent, LIST_CHUNKS, POWER_EVENTS,
    STORAGE_COMMANDS, SYNC_COMMANDS, SYNC_EVENTS, SYNC_LOANS, UPLOAD_BEGINS, UPLOAD_CHUNKS,
    UPLOAD_RESULTS, UPLOAD_RETURNS,
};
use app_core::{SyncError, WifiCredentials};
use embassy_executor::Spawner;
use embassy_futures::join::join;
use embassy_futures::select::select;
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{
    Config as NetConfig, IpAddress, Ipv4Address, Ipv4Cidr, Runner, Stack, StackResources,
    StaticConfigV4,
};
use embassy_time::{with_timeout, Duration, Timer};
use esp_hal::peripherals::WIFI;
use esp_hal::rng::Rng;
use esp_radio::wifi::{
    ap::AccessPointConfig, scan::ScanConfig, sta::StationConfig, AuthenticationMethod,
    Config as WifiConfig, ControllerConfig, Interface, WifiController,
};
use proto::captive;
use proto::mdns::{self, ReplyTarget, MDNS_MAX_REPLY_LEN, MDNS_MULTICAST_IP, MDNS_PORT};
use proto::upload::{encode_chunk_header, parse_shelf_route, ShelfRoute};

// Measured first-association joins ran ~21 s; give them headroom.
const JOIN_TIMEOUT: Duration = Duration::from_secs(35);
const DHCP_TIMEOUT: Duration = Duration::from_secs(15);
const PORTAL_SSID: &str = display::AP_SSID;
const PORTAL_IP: [u8; 4] = [192, 168, 4, 1];

#[cfg(not(feature = "device-x3"))]
const DEVICE_LABEL: &str = "X4";
#[cfg(feature = "device-x3")]
const DEVICE_LABEL: &str = "X3";

/// Compile-time station credentials for the dev phase:
/// `XTEINK_WIFI_SSID=... XTEINK_WIFI_PASS=... cargo build ...`
pub fn credentials() -> Option<(&'static str, &'static str)> {
    Some((
        option_env!("XTEINK_WIFI_SSID")?,
        option_env!("XTEINK_WIFI_PASS")?,
    ))
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
async fn ap_net_task(mut runner: Runner<'static, Interface>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
pub async fn run(spawner: Spawner, wifi: WIFI<'static>) {
    // Idle until Start or StartHotspot; Exit before any radio work is a no-op
    // because nothing has been loaned yet.
    let direct_hotspot = loop {
        match SYNC_COMMANDS.receive().await {
            SyncCommand::Start => break false,
            SyncCommand::StartHotspot => break true,
            SyncCommand::Exit => {}
        }
    };
    // The radio needs the chip awake; the session ends in a reset.
    crate::light_sleep::hold(crate::light_sleep::Hold::Wifi);

    // The loan request runs through the storage queue so it serializes
    // behind any in-flight SD work, then the memory comes back to us.
    STORAGE_COMMANDS.send(StorageCommand::LoanSyncMemory).await;
    let loan = SYNC_LOANS.receive().await;
    sync_mem::donate_heap(loan.heap_a, loan.heap_b);
    let SyncLoan {
        tcp_rx,
        tcp_tx,
        http_a,
        http_b,
        wifi: stored_credentials,
        ..
    } = loan;

    // Stored credentials from the portal beat the compile-time dev pair;
    // neither present (or explicit hotspot mode) runs the AP portal + shelf.
    let resolved = stored_credentials.or_else(|| {
        credentials().and_then(|(ssid, password)| WifiCredentials::from_strs(ssid, password))
    });

    let rng = Rng::new();
    let seed = (u64::from(rng.random()) << 32) | u64::from(rng.random());
    // The radio serves the browser shelf page and uploads from a small loaned
    // heap. Default buffering (10 static RX bufs at ~1.6 KB each, 32 dynamic,
    // AMPDU on) would blow it; the heap also lost its dram2 share to the main
    // stack (see sync_mem).
    let radio_config = ControllerConfig::default()
        .with_static_rx_buf_num(4)
        .with_dynamic_rx_buf_num(8)
        .with_dynamic_tx_buf_num(8)
        .with_ampdu_rx_enable(false)
        .with_ampdu_tx_enable(false);
    let mut controller = match WifiController::new(wifi, radio_config) {
        Ok(controller) => controller,
        Err(err) => {
            esp_println::println!("wifi: init failed: {:?}", err);
            send_event(SyncEvent::Failed(SyncError::RadioInit));
            park_until_exit().await;
        }
    };

    if direct_hotspot || resolved.is_none() {
        run_ap(
            spawner,
            &mut controller,
            seed,
            tcp_rx,
            tcp_tx,
            http_a,
            http_b,
            direct_hotspot,
        )
        .await;
    }

    let creds = resolved.expect("checked above");
    let device = Interface::station();

    let resources: &'static mut StackResources<4> =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(StackResources::new()));
    let (stack, runner) = embassy_net::new(
        device,
        NetConfig::dhcpv4(Default::default()),
        resources,
        seed,
    );
    spawner.spawn(net_task(runner).unwrap());

    let mut session = Session {
        controller,
        stack,
        started: false,
    };

    // First Start already consumed; later Starts are Confirm retries
    // from the error screen. A successful join falls through to the
    // book server + mDNS responder, which run until the session's reset.
    let ip = loop {
        match session.attempt(creds.ssid(), creds.password()).await {
            Ok(ip) => break ip,
            Err(error) => send_event(SyncEvent::Failed(error)),
        }
        match SYNC_COMMANDS.receive().await {
            SyncCommand::Start | SyncCommand::StartHotspot => {}
            SyncCommand::Exit => reset_now(),
        }
    };

    let stack = session.stack;
    esp_println::println!(
        "upload: serving at http://marigold.local and http://{}.{}.{}.{}",
        ip[0],
        ip[1],
        ip[2],
        ip[3]
    );
    send_event(SyncEvent::Serving(ip));
    select(
        exit_after_uploads(),
        join(
            mdns_responder(stack, ip),
            shelf_server(stack, tcp_rx, tcp_tx, http_a, http_b, ServerMode::Station),
        ),
    )
    .await;
    unreachable!()
}

/// Exit first stops socket intake (the sibling server future is cancelled
/// when this completes), then asks the board I/O task to abort/close any FAT
/// writer and waits for proof that the SD session has been reclaimed.
async fn exit_after_uploads() -> ! {
    loop {
        if let SyncCommand::Exit = SYNC_COMMANDS.receive().await {
            if crate::upload::UPLOAD_SESSION_ACTIVE.load(portable_atomic::Ordering::SeqCst) {
                crate::UPLOAD_STOP_REQUESTS.send(()).await;
                crate::UPLOAD_STOPPED.receive().await;
            }
            reset_now();
        }
    }
}

// ------------------------------------------------------------------
// mDNS responder (`marigold.local`)
// ------------------------------------------------------------------

async fn mdns_responder(stack: Stack<'static>, ip: [u8; 4]) -> ! {
    let mdns_ip = Ipv4Address::new(
        MDNS_MULTICAST_IP[0],
        MDNS_MULTICAST_IP[1],
        MDNS_MULTICAST_IP[2],
        MDNS_MULTICAST_IP[3],
    );
    if let Err(err) = stack.join_multicast_group(mdns_ip) {
        esp_println::println!("mdns: join multicast failed: {:?}", err);
    }

    let rx_buf = alloc::vec![0u8; 512].leak();
    let tx_buf = alloc::vec![0u8; 512].leak();
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 2];
    let mut socket = UdpSocket::new(stack, &mut rx_meta, rx_buf, &mut tx_meta, tx_buf);
    if socket.bind(MDNS_PORT).is_err() {
        esp_println::println!("mdns: bind 5353 failed");
        core::future::pending::<()>().await;
    }

    let multicast_dest = (IpAddress::Ipv4(mdns_ip), MDNS_PORT);
    let mut packet = alloc::vec![0u8; 320];
    let mut reply = alloc::vec![0u8; MDNS_MAX_REPLY_LEN];

    // Send two proactive announcements so LAN hosts cache marigold.local quickly.
    if let Some(len) = mdns::encode_announcement(ip, &mut reply) {
        let _ = socket.send_to(&reply[..len], multicast_dest).await;
        Timer::after_millis(250).await;
        let _ = socket.send_to(&reply[..len], multicast_dest).await;
    }

    loop {
        let Ok((len, meta)) = socket.recv_from(&mut packet).await else {
            continue;
        };
        if let Some(ans) = mdns::handle_query(&packet[..len], meta.endpoint.port, ip, &mut reply) {
            let dest = match ans.target {
                ReplyTarget::Multicast => multicast_dest,
                ReplyTarget::Unicast => (meta.endpoint.addr, meta.endpoint.port),
            };
            let _ = socket.send_to(&reply[..ans.len], dest).await;
        }
    }
}

// ------------------------------------------------------------------
// Unified Shelf + Portal HTTP server
// ------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ServerMode {
    Station,
    Ap {
        default_to_wifi: bool,
        network_options: &'static [u8],
    },
}

const SHELF_HEAD_PREFIX: &str = concat!(
    r##"<!doctype html><html><head>"##,
    r##"<meta charset=utf-8>"##,
    r##"<meta name=viewport content="width=device-width,initial-scale=1">"##,
    r##"<title>Marigold Shelf · "##,
);

const SHELF_HEAD_STYLE: &str = concat!(
    r##"</title><style>"##,
    r##"body{font-family:Georgia,'Times New Roman',serif;margin:2em auto;"##,
    r##"max-width:30em;padding:0 1.1em;color:#1a1a1a;background:#fbfbf8}"##,
    r##"nav{display:flex;gap:.5em;margin-bottom:1.4em;border-bottom:1px solid #d8d5cc;padding-bottom:.6em}"##,
    r##"nav a,nav button{font:inherit;font-size:.78em;letter-spacing:.18em;text-transform:uppercase;"##,
    r##"background:none;border:0;padding:.35em .7em;color:#777;text-decoration:none;cursor:pointer;border-radius:3px}"##,
    r##"nav .on{color:#1a1a1a;background:#eceae2;font-weight:600}"##,
    r##"nav .sep{margin-left:auto;color:#666;border:1px solid #ccc}"##,
    r##"h2{font-size:.8em;font-weight:600;letter-spacing:.22em;"##,
    r##"text-transform:uppercase;margin:1.8em 0 .7em}"##,
    r##"h2:before{content:'— '}"##,
    r##".pane{display:none}.pane.on{display:block}"##,
    r##"ul{list-style:none;margin:0;padding:0}"##,
    r##"li{display:flex;align-items:baseline;justify-content:space-between;"##,
    r##"gap:1em;padding:.45em 0;border-bottom:1px dotted #bbb}"##,
    r##"li .meta{font-size:.8em;color:#777;white-space:nowrap}"##,
    r##"li i{color:#777}"##,
    r##"a.del{font-size:.7em;letter-spacing:.18em;text-transform:uppercase;"##,
    r##"color:#888;text-decoration:none;white-space:nowrap;cursor:pointer}"##,
    r##"a.del:hover{color:#1a1a1a}"##,
    r##".drop{border:1px dashed #999;border-radius:3px;padding:1.8em 1em;"##,
    r##"text-align:center;color:#666;font-style:italic;cursor:pointer}"##,
    r##".drop.over{border-color:#1a1a1a;color:#1a1a1a;background:#f3f1ea}"##,
    r##".note{font-size:.85em;color:#666;font-style:italic;margin:.4em 0 1em}"##,
    r##"progress{width:7em;height:.45em;accent-color:#1a1a1a}"##,
    r##"footer{margin-top:2.8em;text-align:center;font-style:italic;"##,
    r##"color:#777;font-size:.85em}"##,
    r##"</style></head><body>"##,
);

const SHELF_AP_LINK: &str = r##"<a class=sep href=/wifi>Wi-Fi Setup</a>"##;

const SHELF_BODY: &str = concat!(
    r##"<nav id=tabs>"##,
    r##"<button class=on data-t=books>Books</button>"##,
    r##"<button data-t=fonts>Fonts</button>"##,
    r##"<button data-t=fw>Firmware</button>"##,
);

const SHELF_BODY_AFTER_NAV: &str = concat!(
    r##"</nav>"##,
    r##"<section id=p-books class="pane on">"##,
    r##"<h2>Add books</h2>"##,
    r##"<div id=d-books class=drop>drop EPUB files here — or tap to choose</div>"##,
    r##"<input id=f-books type=file accept=.epub multiple hidden>"##,
    r##"<ul id=q-books></ul>"##,
    r##"<h2 id=h-books>Books</h2><ul id=l-books><li><i>reading the card …</i></li></ul>"##,
    r##"</section>"##,
    r##"<section id=p-fonts class=pane>"##,
    r##"<h2>Add custom font (.fnt)</h2>"##,
    r##"<p class=note>Installs validated Marigold .fnt packs into /XTEINK/FONTS.</p>"##,
    r##"<div id=d-fonts class=drop>drop .fnt font packs here — or tap to choose</div>"##,
    r##"<input id=f-fonts type=file accept=.fnt multiple hidden>"##,
    r##"<ul id=q-fonts></ul>"##,
    r##"<h2 id=h-fonts>Installed fonts</h2><ul id=l-fonts><li><i>reading …</i></li></ul>"##,
    r##"</section>"##,
    r##"<section id=p-fw class=pane>"##,
    r##"<h2>Upload firmware (.bin)</h2>"##,
    r##"<p class=note>Validates ESP32-C3 images and saves to the card root (never flashes directly). After pressing <b>done</b>, install via <b>Settings → Firmware update</b>.</p>"##,
    r##"<div id=d-fw class=drop>drop .bin firmware here — or tap to choose</div>"##,
    r##"<input id=f-fw type=file accept=.bin hidden>"##,
    r##"<ul id=q-fw></ul>"##,
    r##"<h2 id=h-fw>Firmware on card</h2><ul id=l-fw><li><i>reading …</i></li></ul>"##,
    r##"</section>"##,
    r##"<footer>changes appear on the reader after it restarts · press <b>done</b> there to finish</footer>"##,
    r##"<script>"##,
    r##"const $=id=>document.getElementById(id),NL=String.fromCharCode(10);"##,
    r##"const loaded={books:0,fonts:0,fw:0};"##,
    r##"function kb(n){n=+n||0;return n>=1048576?(n/1048576).toFixed(2)+' MB':Math.max(1,Math.round(n/1024))+' KB'}"##,
    r##"function row(label,meta){const li=document.createElement('li'),s=document.createElement('span');"##,
    r##"s.textContent=label;li.appendChild(s);"##,
    r##"if(meta){const m=document.createElement('span');m.className='meta';m.textContent=meta;li.appendChild(m)}"##,
    r##"return li}"##,
    r##"async function getText(url){for(let i=0;i<6;i++){try{const r=await fetch(url);if(r.ok)return await r.text()}catch(e){}await new Promise(d=>setTimeout(d,500))}return null}"##,
    r##"async function loadBooks(){const ul=$('l-books');const text=await getText('/list');"##,
    r##"ul.textContent='';if(text===null){ul.appendChild(row('— the card did not answer —'));return}"##,
    r##"const lines=text.split(NL).filter(Boolean);$('h-books').textContent='Books ('+lines.length+')';"##,
    r##"if(!lines.length){ul.appendChild(row('— nothing yet —'));return}"##,
    r##"for(const line of lines){const[flag,open,label]=line.split('|');const li=row(label||open);"##,
    r##"const a=document.createElement('a');a.className='del';a.textContent='remove';"##,
    r##"a.onclick=async()=>{if(!confirm('Remove '+(label||open)+'?'))return;"##,
    r##"const r=await fetch('/delete?name='+encodeURIComponent(open)+(flag==='R'?'&root=1':''),{method:'POST'});"##,
    r##"if(r.ok)loadBooks()};li.appendChild(a);ul.appendChild(li)}}"##,
    r##"async function loadAssets(url,ulId,hId,title,delUrl,reload){const ul=$(ulId);const text=await getText(url);"##,
    r##"ul.textContent='';if(text===null){ul.appendChild(row('— the card did not answer —'));return}"##,
    r##"const lines=text.split(NL).filter(Boolean);$(hId).textContent=title+' ('+lines.length+')';"##,
    r##"if(!lines.length){ul.appendChild(row('— none installed —'));return}"##,
    r##"for(const line of lines){const[open,label,sz]=line.split('|');const li=row(label||open,kb(sz));"##,
    r##"const a=document.createElement('a');a.className='del';a.textContent='remove';"##,
    r##"a.onclick=async()=>{if(!confirm('Remove '+(label||open)+'?'))return;"##,
    r##"const r=await fetch(delUrl+'?name='+encodeURIComponent(open),{method:'POST'});"##,
    r##"if(r.ok)reload()};li.appendChild(a);ul.appendChild(li)}}"##,
    r##"const loadFonts=()=>loadAssets('/fonts','l-fonts','h-fonts','Installed fonts','/font-delete',loadFonts);"##,
    r##"const loadFw=()=>loadAssets('/firmware','l-fw','h-fw','Firmware on card','/firmware-delete',loadFw);"##,
    r##"function send(files,endpoint,qId,reload){const q=$(qId);"##,
    r##"[...files].reduce((c,f)=>c.then(()=>new Promise(done=>{"##,
    r##"const li=row(f.name),bar=document.createElement('progress');bar.max=1;bar.value=0;"##,
    r##"li.appendChild(bar);q.appendChild(li);const xhr=new XMLHttpRequest();"##,
    r##"xhr.open('POST',endpoint+'?name='+encodeURIComponent(f.name));"##,
    r##"xhr.upload.onprogress=e=>{if(e.lengthComputable)bar.value=e.loaded/e.total};"##,
    r##"xhr.onloadend=()=>{bar.remove();const ok=xhr.status===200;"##,
    r##"li.appendChild(document.createTextNode(ok?' ✓':' — '+(xhr.responseText||'failed')));"##,
    r##"if(ok)reload();done()};xhr.send(f)})),Promise.resolve())}"##,
    r##"function wire(dId,fId,qId,ep,reload){const d=$(dId),i=$(fId);"##,
    r##"d.onclick=()=>i.click();i.onchange=()=>{send(i.files,ep,qId,reload);i.value=''};"##,
    r##"d.ondragover=e=>{e.preventDefault();d.classList.add('over')};"##,
    r##"d.ondragleave=()=>d.classList.remove('over');"##,
    r##"d.ondrop=e=>{e.preventDefault();d.classList.remove('over');send(e.dataTransfer.files,ep,qId,reload)}}"##,
    r##"wire('d-books','f-books','q-books','/upload',loadBooks);"##,
    r##"wire('d-fonts','f-fonts','q-fonts','/font',loadFonts);"##,
    r##"wire('d-fw','f-fw','q-fw','/firmware',loadFw);"##,
    r##"document.querySelectorAll('#tabs button').forEach(b=>b.onclick=()=>{"##,
    r##"const t=b.dataset.t;document.querySelectorAll('#tabs button').forEach(x=>x.classList.toggle('on',x===b));"##,
    r##"document.querySelectorAll('.pane').forEach(p=>p.classList.toggle('on',p.id==='p-'+t));"##,
    r##"if(!loaded[t]){loaded[t]=1;if(t==='fonts')loadFonts();else if(t==='fw')loadFw()}});"##,
    r##"loaded.books=1;loadBooks();"##,
    r##"</script></body></html>"##,
);

/// Serves the shelf UI, streams listings (`/list`, `/fonts`, `/firmware`),
/// streams validated uploads (`/upload`, `/font`, `/firmware`), handles
/// removals, and in AP mode also serves the Wi-Fi credential setup form.
async fn shelf_server(
    stack: Stack<'static>,
    tcp_rx: &'static mut [u8],
    tcp_tx: &'static mut [u8],
    request_buf: &'static mut [u8],
    http_b: &'static mut [u8],
    mode: ServerMode,
) -> ! {
    // Reuse the static loaned 4 KB `http_b` plus one 4 KB heap buffer for
    // 2-buffer ping-pong uploads and streamed listings.
    let mut pool: heapless::Vec<&'static mut [u8], 2> = heapless::Vec::new();
    let _ = pool.push(http_b);
    let _ = pool.push(alloc::vec![0u8; 4096].leak());
    let mut session_started = false;

    loop {
        let mut socket = TcpSocket::new(stack, &mut *tcp_rx, &mut *tcp_tx);
        socket.set_timeout(Some(Duration::from_secs(30)));
        if socket.accept(80).await.is_err() {
            continue;
        }
        note_browser_activity();

        let mut filled = 0;
        let head = loop {
            if filled == request_buf.len() {
                break None;
            }
            let Ok(read) = socket.read(&mut request_buf[filled..]).await else {
                break None;
            };
            if read == 0 {
                break None;
            }
            filled += read;
            if let Some(head) = captive::parse_request_head(&request_buf[..filled]) {
                break Some((
                    head.method.len(),
                    head.path.len(),
                    head.content_length,
                    head.body_start,
                ));
            }
        };
        let Some((method_len, path_len, content_length, body_start)) = head else {
            socket.close();
            continue;
        };

        let path_at = method_len + 1;
        let method = request_buf.get(..method_len).unwrap_or(b"");
        let path = request_buf.get(path_at..path_at + path_len).unwrap_or(b"/");
        let route = parse_shelf_route(method, path);

        match route {
            ShelfRoute::ListBooks => {
                stream_list_response(
                    &mut socket,
                    UploadBegin::ListBooks,
                    &mut pool,
                    &mut session_started,
                )
                .await;
            }
            ShelfRoute::ListFonts => {
                stream_list_response(
                    &mut socket,
                    UploadBegin::ListFonts,
                    &mut pool,
                    &mut session_started,
                )
                .await;
            }
            ShelfRoute::ListFirmware => {
                stream_list_response(
                    &mut socket,
                    UploadBegin::ListFirmware,
                    &mut pool,
                    &mut session_started,
                )
                .await;
            }
            ShelfRoute::DeleteBook { raw_name, in_books } => {
                let status = match valid_book_short_name(raw_name) {
                    Some(name) => {
                        ensure_upload_session(&mut session_started).await;
                        UPLOAD_BEGINS
                            .send(UploadBegin::DeleteBook { name, in_books })
                            .await;
                        UPLOAD_RESULTS.receive().await
                    }
                    None => UploadStatus::InvalidFormat,
                };
                write_upload_status(&mut socket, status, "deleted").await;
            }
            ShelfRoute::DeleteFont { raw_name } => {
                let status = match valid_font_short_name(raw_name) {
                    Some(name) => {
                        ensure_upload_session(&mut session_started).await;
                        UPLOAD_BEGINS.send(UploadBegin::DeleteFont { name }).await;
                        UPLOAD_RESULTS.receive().await
                    }
                    None => UploadStatus::InvalidFormat,
                };
                write_upload_status(&mut socket, status, "deleted").await;
            }
            ShelfRoute::DeleteFirmware { raw_name } => {
                let status = match valid_firmware_short_name(raw_name) {
                    Some(name) => {
                        ensure_upload_session(&mut session_started).await;
                        UPLOAD_BEGINS
                            .send(UploadBegin::DeleteFirmware { name })
                            .await;
                        UPLOAD_RESULTS.receive().await
                    }
                    None => UploadStatus::InvalidFormat,
                };
                write_upload_status(&mut socket, status, "deleted").await;
            }
            ShelfRoute::UploadBook { raw_name } => {
                let long_name = wireless_epub_filename(raw_name);
                let name = upload_short_alias(long_name.as_str(), 0);
                esp_println::println!("upload: book '{}' {} bytes", name, content_length);
                ensure_upload_session(&mut session_started).await;
                let status = stream_upload(
                    &mut socket,
                    request_buf,
                    body_start..filled,
                    content_length,
                    UploadBegin::WriteBook { name, long_name },
                    &mut pool,
                )
                .await;
                write_upload_status(&mut socket, status, "stored").await;
            }
            ShelfRoute::UploadFont { raw_name } => {
                let long_name = wireless_font_filename(raw_name);
                let name = upload_font_short_alias(long_name.as_str(), 0);
                esp_println::println!("upload: font '{}' {} bytes", name, content_length);
                ensure_upload_session(&mut session_started).await;
                let status = stream_upload(
                    &mut socket,
                    request_buf,
                    body_start..filled,
                    content_length,
                    UploadBegin::WriteFont {
                        name,
                        long_name,
                        expected_len: content_length,
                    },
                    &mut pool,
                )
                .await;
                write_upload_status(&mut socket, status, "stored").await;
            }
            ShelfRoute::UploadFirmware { raw_name } => {
                let long_name = wireless_firmware_filename(raw_name);
                let name = upload_firmware_short_alias(long_name.as_str(), 0);
                esp_println::println!("upload: firmware '{}' {} bytes", name, content_length);
                ensure_upload_session(&mut session_started).await;
                let status = stream_upload(
                    &mut socket,
                    request_buf,
                    body_start..filled,
                    content_length,
                    UploadBegin::WriteFirmware {
                        name,
                        long_name,
                        expected_len: content_length,
                    },
                    &mut pool,
                )
                .await;
                write_upload_status(&mut socket, status, "stored").await;
            }
            ShelfRoute::SaveWifi => {
                if let ServerMode::Ap {
                    network_options, ..
                } = mode
                {
                    let body_end = body_start.saturating_add(content_length);
                    while filled < body_end && filled < request_buf.len() {
                        match socket.read(&mut request_buf[filled..]).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => filled += n,
                        }
                    }
                    let saved = if filled >= body_end {
                        save_portal_credentials(&request_buf[body_start..body_end], session_started)
                            .await
                    } else {
                        false
                    };
                    if saved {
                        let _ = write_saved_page(&mut socket).await;
                    } else {
                        let _ = write_portal_page(&mut socket, network_options).await;
                    }
                } else {
                    let _ = write_shelf_page(&mut socket, false).await;
                }
            }
            ShelfRoute::WifiSetupPage => match mode {
                ServerMode::Ap {
                    network_options, ..
                } => {
                    let _ = write_portal_page(&mut socket, network_options).await;
                }
                ServerMode::Station => {
                    let _ = write_shelf_page(&mut socket, false).await;
                }
            },
            ShelfRoute::ShelfPage => {
                let _ = write_shelf_page(&mut socket, matches!(mode, ServerMode::Ap { .. })).await;
            }
            ShelfRoute::Landing => match mode {
                ServerMode::Ap {
                    default_to_wifi: true,
                    network_options,
                } => {
                    let _ = write_portal_page(&mut socket, network_options).await;
                }
                ServerMode::Ap {
                    default_to_wifi: false,
                    ..
                } => {
                    let _ = write_shelf_page(&mut socket, true).await;
                }
                ServerMode::Station => {
                    let _ = write_shelf_page(&mut socket, false).await;
                }
            },
        }

        socket.close();
        let _ = with_timeout(Duration::from_secs(2), socket.flush()).await;
    }
}

async fn ensure_upload_session(session_started: &mut bool) {
    if !*session_started {
        crate::upload::UPLOAD_SESSION_ACTIVE.store(true, portable_atomic::Ordering::SeqCst);
        STORAGE_COMMANDS.send(StorageCommand::ReceiveUpload).await;
        *session_started = true;
    }
}

/// Streams a live `/list`, `/fonts`, or `/firmware` response from the SD
/// upload session using HTTP/1.1 `Transfer-Encoding: chunked`.
async fn stream_list_response(
    socket: &mut TcpSocket<'_>,
    begin: UploadBegin,
    pool: &mut heapless::Vec<&'static mut [u8], 2>,
    session_started: &mut bool,
) {
    ensure_upload_session(session_started).await;
    let Some(buffer) = pool.pop() else {
        let _ = write_http_response(socket, "503 Service Unavailable", "busy").await;
        return;
    };
    UPLOAD_BEGINS.send(begin).await;
    UPLOAD_CHUNKS
        .send(UploadChunk {
            buffer: Some(buffer),
            len: 0,
            last: false,
            abort: false,
        })
        .await;

    let mut chunk = LIST_CHUNKS.receive().await;
    if !chunk.ok {
        let _ = pool.push(chunk.buffer);
        let _ = write_http_response(socket, "503 Service Unavailable", "sd error").await;
        return;
    }

    let mut write_failed = write_all(
        socket,
        b"HTTP/1.1 200 OK\r\ncache-control: no-store\r\ncontent-type: text/plain; charset=utf-8\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
    )
    .await
    .is_err();

    loop {
        if !write_failed && chunk.len > 0 {
            let mut hdr_buf = [0u8; 10];
            let hdr = encode_chunk_header(chunk.len, &mut hdr_buf);
            if write_all(socket, hdr).await.is_err()
                || write_all(socket, &chunk.buffer[..chunk.len]).await.is_err()
                || write_all(socket, b"\r\n").await.is_err()
            {
                write_failed = true;
            }
        }
        if chunk.last {
            let _ = pool.push(chunk.buffer);
            if !write_failed {
                let _ = write_all(socket, b"0\r\n\r\n").await;
            }
            break;
        }
        if write_failed {
            // Abort the SD listing cleanly and reclaim the loaned buffer.
            UPLOAD_CHUNKS
                .send(UploadChunk {
                    buffer: Some(chunk.buffer),
                    len: 0,
                    last: true,
                    abort: true,
                })
                .await;
            let returned = UPLOAD_RETURNS.receive().await;
            let _ = pool.push(returned);
            break;
        }
        note_browser_activity();
        UPLOAD_CHUNKS
            .send(UploadChunk {
                buffer: Some(chunk.buffer),
                len: 0,
                last: false,
                abort: false,
            })
            .await;
        chunk = LIST_CHUNKS.receive().await;
    }
}

/// Streams one uploaded file body (book, font, or firmware) to the display task.
async fn stream_upload(
    socket: &mut TcpSocket<'_>,
    request_buf: &[u8],
    leftover: core::ops::Range<usize>,
    content_length: usize,
    begin: UploadBegin,
    pool: &mut heapless::Vec<&'static mut [u8], 2>,
) -> UploadStatus {
    crate::upload::UPLOAD_IN_FLIGHT.store(true, portable_atomic::Ordering::SeqCst);
    UPLOAD_BEGINS.send(begin).await;

    let mut leftover = &request_buf[leftover];
    if leftover.len() > content_length {
        leftover = &leftover[..content_length];
    }
    let mut remaining = content_length;
    let mut failed = false;
    while remaining > 0 && !failed {
        let buffer = match pool.pop() {
            Some(buffer) => buffer,
            None => UPLOAD_RETURNS.receive().await,
        };
        let mut len = 0;
        if !leftover.is_empty() {
            let take = leftover.len().min(buffer.len());
            buffer[..take].copy_from_slice(&leftover[..take]);
            leftover = &leftover[take..];
            len = take;
        }
        while len < buffer.len() && len < remaining {
            let window = buffer.len().min(remaining);
            match socket.read(&mut buffer[len..window]).await {
                Ok(0) | Err(_) => {
                    failed = true;
                    break;
                }
                Ok(read) => len += read,
            }
        }
        remaining -= len.min(remaining);
        // A long upload is one request; keep idle sleep away while it flows.
        note_browser_activity();
        UPLOAD_CHUNKS
            .send(UploadChunk {
                buffer: Some(buffer),
                len,
                last: remaining == 0 && !failed,
                abort: failed,
            })
            .await;
    }
    if content_length == 0 {
        UPLOAD_CHUNKS
            .send(UploadChunk {
                buffer: None,
                len: 0,
                last: true,
                abort: true,
            })
            .await;
    }
    let result = UPLOAD_RESULTS.receive().await;
    crate::upload::UPLOAD_IN_FLIGHT.store(false, portable_atomic::Ordering::SeqCst);
    while pool.len() < 2 {
        match UPLOAD_RETURNS.try_receive() {
            Ok(buffer) => {
                let _ = pool.push(buffer);
            }
            Err(_) => break,
        }
    }
    if failed {
        UploadStatus::StorageError
    } else {
        result
    }
}

async fn write_upload_status(socket: &mut TcpSocket<'_>, status: UploadStatus, ok_body: &str) {
    let (code, body) = match status {
        UploadStatus::Ok => ("200 OK", ok_body),
        UploadStatus::AlreadyExists => ("409 Conflict", "already exists"),
        UploadStatus::InvalidFormat => ("400 Bad Request", "invalid file"),
        UploadStatus::NotFound => ("404 Not Found", "not found"),
        UploadStatus::StorageError => ("507 Insufficient Storage", "storage error"),
    };
    let _ = write_http_response(socket, code, body).await;
}

async fn write_shelf_page(
    socket: &mut TcpSocket<'_>,
    ap_mode: bool,
) -> Result<(), embassy_net::tcp::Error> {
    write_all(
        socket,
        b"HTTP/1.1 200 OK\r\ncache-control: no-store\r\ncontent-type: text/html; charset=utf-8\r\nconnection: close\r\n\r\n",
    )
    .await?;
    write_all(socket, SHELF_HEAD_PREFIX.as_bytes()).await?;
    write_all(socket, DEVICE_LABEL.as_bytes()).await?;
    write_all(socket, SHELF_HEAD_STYLE.as_bytes()).await?;
    write_all(socket, SHELF_BODY.as_bytes()).await?;
    if ap_mode {
        write_all(socket, SHELF_AP_LINK.as_bytes()).await?;
    }
    write_all(socket, SHELF_BODY_AFTER_NAV.as_bytes()).await
}

// ------------------------------------------------------------------
// AP Hotspot (Onboarding Portal + Direct Transfer Mode)
// ------------------------------------------------------------------

const PORTAL_PAGE_HEAD: &str = concat!(
    "<!doctype html><html><head>",
    "<meta charset=utf-8>",
    "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
    "<title>XTEINK ",
);

const PORTAL_PAGE_STYLE: &str = concat!(
    "</title>",
    "<style>body{font-family:Georgia,serif;margin:2em auto;max-width:24em;",
    "padding:0 1em;color:#222;background:#fbfbf8}",
    "nav{display:flex;gap:.5em;margin-bottom:1.4em;border-bottom:1px solid #d8d5cc;padding-bottom:.6em}",
    "nav a{font-size:.78em;letter-spacing:.18em;text-transform:uppercase;padding:.35em .7em;",
    "color:#777;text-decoration:none;border-radius:3px}",
    "nav .on{color:#1a1a1a;background:#eceae2;font-weight:600}",
    "h1{font-size:1.25em;letter-spacing:.08em}",
    "label{display:block;margin:1em 0 .2em}",
    "input,select{width:100%;font-size:1.05em;padding:.5em;border:1px solid #999;",
    "border-radius:4px;box-sizing:border-box}",
    "button{margin-top:1.2em;font-size:1.05em;padding:.6em 1.6em;",
    "border:1px solid #222;background:#222;color:#fff;border-radius:4px}",
    "</style></head><body>",
    "<nav><a href=/shelf>Direct Shelf</a><a class=on href=/wifi>Wi-Fi Setup</a></nav>",
    "<h1>XTEINK&nbsp;",
);

const PORTAL_PAGE_FORM: &str = concat!(
    "</h1>",
    "<p>Connect this reader to your Wi-Fi network, or open <b>Direct Shelf</b> above to transfer books without a router.</p>",
    "<form method=post action=/save>",
    "<label>Network</label><select name=ssid>",
);

const PORTAL_PAGE_SUFFIX: &str = concat!(
    "<option value=\"\">Other or hidden network</option></select>",
    "<label>Other network name</label><input name=ssid_custom maxlength=32>",
    "<label>Password</label><input name=pass type=password maxlength=64>",
    "<button>Save</button></form></body></html>",
);

const SAVED_PAGE_PREFIX: &str = concat!(
    "<!doctype html><html><head>",
    "<meta charset=utf-8>",
    "<meta name=viewport content=\"width=device-width,initial-scale=1\">",
    "<title>XTEINK ",
);

const SAVED_PAGE_BODY: &str = concat!(
    "</title>",
    "<style>body{font-family:Georgia,serif;margin:2.5em auto;max-width:22em;",
    "padding:0 1em;color:#222;background:#fbfbf8}h1{font-size:1.25em;letter-spacing:.08em}",
    "</style></head><body><h1>Saved</h1>",
    "<p>Back on the reader: press <i>done</i>, then connect to your network.</p>",
    "<p>You can also <a href=/shelf>open the Direct Shelf</a> now.</p></body></html>",
);

/// The hotspot mode: open AP (`XTEINK-X4` / `XTEINK-X3`), captive DHCP + DNS,
/// mDNS (`marigold.local`), and the unified Shelf + Wi-Fi Setup HTTP server.
#[allow(clippy::too_many_arguments)]
async fn run_ap(
    spawner: Spawner,
    controller: &mut WifiController<'static>,
    seed: u64,
    tcp_rx: &'static mut [u8],
    tcp_tx: &'static mut [u8],
    http_a: &'static mut [u8],
    http_b: &'static mut [u8],
    direct_hotspot: bool,
) -> ! {
    // Scan nearby networks into http_b, then compact into a right-sized slice
    // so the full 4 KB http_b stays free for the upload/list buffer pool.
    let options_len = scan_network_options(controller, &mut http_b[..2048]).await;
    let network_options: &'static [u8] = if options_len > 0 {
        let mut copy = alloc::vec::Vec::with_capacity(options_len);
        copy.extend_from_slice(&http_b[..options_len]);
        copy.leak()
    } else {
        &[]
    };

    let device = Interface::access_point();
    let config = WifiConfig::AccessPoint(AccessPointConfig::default().with_ssid(PORTAL_SSID));
    if controller.set_config(&config).is_err() {
        esp_println::println!("portal: ap start failed");
        send_event(SyncEvent::Failed(SyncError::RadioInit));
        park_until_exit().await;
    }

    let portal = Ipv4Address::new(PORTAL_IP[0], PORTAL_IP[1], PORTAL_IP[2], PORTAL_IP[3]);
    let mut dns_servers: heapless::Vec<Ipv4Address, 3> = heapless::Vec::new();
    let _ = dns_servers.push(portal);
    let resources: &'static mut StackResources<6> =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(StackResources::new()));
    let (stack, runner) = embassy_net::new(
        device,
        NetConfig::ipv4_static(StaticConfigV4 {
            address: Ipv4Cidr::new(portal, 24),
            gateway: Some(portal),
            dns_servers,
        }),
        resources,
        seed,
    );
    spawner.spawn(ap_net_task(runner).unwrap());

    esp_println::println!(
        "ap: up at 192.168.4.1 as {} (direct={})",
        PORTAL_SSID,
        direct_hotspot
    );
    esp_println::println!(
        "wifi: heap used={} free={}",
        esp_alloc::HEAP.used(),
        esp_alloc::HEAP.free()
    );
    send_event(if direct_hotspot {
        SyncEvent::HotspotUp
    } else {
        SyncEvent::PortalUp
    });

    select(
        exit_after_uploads(),
        join(
            join(dhcp_server(stack), dns_server(stack)),
            join(
                mdns_responder(stack, PORTAL_IP),
                shelf_server(
                    stack,
                    tcp_rx,
                    tcp_tx,
                    http_a,
                    http_b,
                    ServerMode::Ap {
                        default_to_wifi: !direct_hotspot,
                        network_options,
                    },
                ),
            ),
        ),
    )
    .await;
    unreachable!()
}

async fn dhcp_server(stack: Stack<'static>) -> ! {
    let rx_buf = alloc::vec![0u8; 1024].leak();
    let tx_buf = alloc::vec![0u8; 1024].leak();
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 2];
    let mut socket = UdpSocket::new(stack, &mut rx_meta, rx_buf, &mut tx_meta, tx_buf);
    if socket.bind(67).is_err() {
        esp_println::println!("portal: dhcp bind failed");
        park_until_exit().await;
    }
    let mut server = captive::DhcpServer::new(PORTAL_IP);
    let mut packet = alloc::vec![0u8; 600];
    let mut reply = alloc::vec![0u8; captive::DHCP_REPLY_LEN];
    loop {
        let Ok((len, _meta)) = socket.recv_from(&mut packet).await else {
            continue;
        };
        if let Some(reply_len) = server.handle(&packet[..len], &mut reply) {
            let _ = socket
                .send_to(&reply[..reply_len], (IpAddress::v4(255, 255, 255, 255), 68))
                .await;
        }
    }
}

async fn dns_server(stack: Stack<'static>) -> ! {
    let rx_buf = alloc::vec![0u8; 768].leak();
    let tx_buf = alloc::vec![0u8; 768].leak();
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 2];
    let mut socket = UdpSocket::new(stack, &mut rx_meta, rx_buf, &mut tx_meta, tx_buf);
    if socket.bind(53).is_err() {
        esp_println::println!("portal: dns bind failed");
        park_until_exit().await;
    }
    let mut query = alloc::vec![0u8; 300];
    let mut answer = alloc::vec![0u8; 360];
    loop {
        let Ok((len, meta)) = socket.recv_from(&mut query).await else {
            continue;
        };
        if let Some(answer_len) = captive::dns_answer(&query[..len], PORTAL_IP, &mut answer) {
            let _ = socket.send_to(&answer[..answer_len], meta).await;
        }
    }
}

async fn save_portal_credentials(body: &[u8], session_started: bool) -> bool {
    let mut ssid_buf = [0u8; 32];
    let mut custom_ssid_buf = [0u8; 32];
    let mut pass_buf = [0u8; 64];
    let selected = captive::form_value(body, "ssid", &mut ssid_buf).unwrap_or("");
    let custom = captive::form_value(body, "ssid_custom", &mut custom_ssid_buf).unwrap_or("");
    let ssid = if custom.is_empty() { selected } else { custom };
    let password = captive::form_value(body, "pass", &mut pass_buf).unwrap_or("");
    let Some(credentials) = WifiCredentials::from_strs(ssid, password) else {
        return false;
    };
    esp_println::println!("portal: credentials captured for '{}'", credentials.ssid());
    let ssid_msg = credentials.ssid_message();
    let ok = if session_started {
        UPLOAD_BEGINS.send(UploadBegin::SaveWifi(credentials)).await;
        UPLOAD_RESULTS.receive().await == UploadStatus::Ok
    } else {
        STORAGE_COMMANDS
            .send(StorageCommand::StoreWifiCredentials(credentials))
            .await;
        crate::WIFI_STORAGE_RESULTS.receive().await
    };
    if !ok {
        esp_println::println!("portal: credential storage failed");
        return false;
    }
    send_event(SyncEvent::CredentialsSaved(ssid_msg));
    true
}

async fn scan_network_options(controller: &mut WifiController<'static>, out: &mut [u8]) -> usize {
    let config = ScanConfig::default().with_max(20);
    let Ok(mut networks) = controller.scan_async(&config).await else {
        esp_println::println!("portal: network scan failed; manual entry remains available");
        return 0;
    };
    networks.sort_by_key(|network| core::cmp::Reverse(network.signal_strength));
    let mut at = 0usize;
    for (index, network) in networks.iter().enumerate() {
        let ssid = network.ssid.as_str();
        if ssid.is_empty()
            || networks[..index]
                .iter()
                .any(|earlier| earlier.ssid.as_str() == ssid)
        {
            continue;
        }
        if !push_bytes(out, &mut at, b"<option value=\"")
            || !push_html_escaped(out, &mut at, ssid.as_bytes())
            || !push_bytes(out, &mut at, b"\">")
            || !push_html_escaped(out, &mut at, ssid.as_bytes())
            || !push_bytes(out, &mut at, b"</option>")
        {
            break;
        }
    }
    esp_println::println!("portal: listed {} bytes of nearby networks", at);
    at
}

fn push_html_escaped(out: &mut [u8], at: &mut usize, value: &[u8]) -> bool {
    for byte in value.iter().copied() {
        let escaped: &[u8] = match byte {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'\"' => b"&quot;",
            b'\'' => b"&#39;",
            _ => core::slice::from_ref(&byte),
        };
        if !push_bytes(out, at, escaped) {
            return false;
        }
    }
    true
}

fn push_bytes(out: &mut [u8], at: &mut usize, value: &[u8]) -> bool {
    let Some(end) = at.checked_add(value.len()) else {
        return false;
    };
    if end > out.len() {
        return false;
    }
    out[*at..end].copy_from_slice(value);
    *at = end;
    true
}

async fn write_portal_page(
    socket: &mut TcpSocket<'_>,
    options: &[u8],
) -> Result<(), embassy_net::tcp::Error> {
    write_all(
        socket,
        b"HTTP/1.1 200 OK\r\ncache-control: no-store\r\ncontent-type: text/html; charset=utf-8\r\nconnection: close\r\n\r\n",
    )
    .await?;
    write_all(socket, PORTAL_PAGE_HEAD.as_bytes()).await?;
    write_all(socket, DEVICE_LABEL.as_bytes()).await?;
    write_all(socket, PORTAL_PAGE_STYLE.as_bytes()).await?;
    write_all(socket, DEVICE_LABEL.as_bytes()).await?;
    write_all(socket, PORTAL_PAGE_FORM.as_bytes()).await?;
    write_all(socket, options).await?;
    write_all(socket, PORTAL_PAGE_SUFFIX.as_bytes()).await
}

async fn write_saved_page(socket: &mut TcpSocket<'_>) -> Result<(), embassy_net::tcp::Error> {
    write_all(
        socket,
        b"HTTP/1.1 200 OK\r\ncache-control: no-store\r\ncontent-type: text/html; charset=utf-8\r\nconnection: close\r\n\r\n",
    )
    .await?;
    write_all(socket, SAVED_PAGE_PREFIX.as_bytes()).await?;
    write_all(socket, DEVICE_LABEL.as_bytes()).await?;
    write_all(socket, SAVED_PAGE_BODY.as_bytes()).await
}

async fn write_http_response(
    socket: &mut TcpSocket<'_>,
    status: &str,
    body: &str,
) -> Result<(), embassy_net::tcp::Error> {
    let mut length = [0u8; 8];
    let mut at = length.len();
    let mut value = body.len();
    loop {
        at -= 1;
        length[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write_all(socket, b"HTTP/1.1 ").await?;
    write_all(socket, status.as_bytes()).await?;
    write_all(
        socket,
        b"\r\ncache-control: no-store\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: ",
    )
    .await?;
    write_all(socket, &length[at..]).await?;
    write_all(socket, b"\r\nconnection: close\r\n\r\n").await?;
    write_all(socket, body.as_bytes()).await
}

async fn write_all(
    socket: &mut TcpSocket<'_>,
    mut data: &[u8],
) -> Result<(), embassy_net::tcp::Error> {
    while !data.is_empty() {
        let written = socket.write(data).await?;
        if written == 0 {
            return Err(embassy_net::tcp::Error::ConnectionReset);
        }
        data = &data[written..];
    }
    Ok(())
}

async fn park_until_exit() -> ! {
    loop {
        if let SyncCommand::Exit = SYNC_COMMANDS.receive().await {
            reset_now();
        }
    }
}

fn reset_now() -> ! {
    esp_println::println!("wifi: sync session over, resetting");
    // Let the message drain the UART before the reset takes the port.
    esp_hal::system::software_reset()
}

fn send_event(event: SyncEvent) {
    if SYNC_EVENTS.try_send(event).is_err() {
        esp_println::println!("wifi: sync event queue full");
    }
}

struct Session {
    controller: WifiController<'static>,
    stack: Stack<'static>,
    started: bool,
}

impl Session {
    /// One join attempt: associate, wait for DHCP, report the address.
    async fn attempt(&mut self, ssid: &str, password: &str) -> Result<[u8; 4], SyncError> {
        send_event(SyncEvent::Connecting);
        self.join(ssid, password).await?;

        let config = with_timeout(DHCP_TIMEOUT, async {
            loop {
                if let Some(config) = self.stack.config_v4() {
                    return config;
                }
                Timer::after_millis(100).await;
            }
        })
        .await
        .map_err(|_| SyncError::Dhcp)?;
        let ip = config.address.address().octets();
        esp_println::println!("wifi: up at {}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        esp_println::println!(
            "wifi: heap used={} free={}",
            esp_alloc::HEAP.used(),
            esp_alloc::HEAP.free()
        );
        send_event(SyncEvent::Connected(ip));
        Ok(ip)
    }

    async fn join(&mut self, ssid: &str, password: &str) -> Result<(), SyncError> {
        if !self.started {
            let config = WifiConfig::Station(
                StationConfig::default()
                    .with_ssid(ssid)
                    .with_password(password.into())
                    .with_auth_method(if password.is_empty() {
                        AuthenticationMethod::None
                    } else {
                        AuthenticationMethod::Wpa2Personal
                    }),
            );
            self.controller
                .set_config(&config)
                .map_err(|_| SyncError::Join)?;
            self.started = true;
        }
        with_timeout(JOIN_TIMEOUT, self.controller.connect_async())
            .await
            .map_err(|_| SyncError::Join)?
            .map(|_| ())
            .map_err(|err| {
                esp_println::println!("wifi: join failed: {:?}", err);
                SyncError::Join
            })
    }
}

/// Browser traffic is user activity: without this, idle sleep (which only
/// hears about button presses) cut off a long upload after ten minutes.
fn note_browser_activity() {
    let _ = POWER_EVENTS.try_send(PowerEvent::Activity);
}
