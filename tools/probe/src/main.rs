//! Vane Probe: a small console tool a Lian Li owner runs once. It lists every
//! Lian Li USB/HID device, reads the original HydroShift LCD / Galahad II LCD
//! family's firmware and status, can show a test picture on the cooler screen,
//! and saves everything to one zip on the Desktop to send back.
//!
//! Protocol for the 0416:7391/7395/7398/7399/739A family follows
//! sgtaziz/lian-li-linux (MIT), crates/lianli-devices/src/hydroshift_lcd.
//! Nothing here changes pump or fan speeds; the only writes are status/firmware
//! queries and (only with the user's yes) the screen test.

use hidapi::{HidApi, HidDevice};
use serde_json::{json, Value};
use std::ffi::CString;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const LIAN_LI_VIDS: [u16; 4] = [0x0416, 0x1CBE, 0x0CF2, 0x1A86];
/// Devices Vane already drives over WinUSB: never opened by the probe.
const DO_NOT_OPEN: [(u16, u16); 2] = [(0x0416, 0x8040), (0x0416, 0x8041)];

// Old HydroShift LCD protocol (A = 64 B report 1, B = 1024 B report 2).
const REPORT_A: u8 = 0x01;
const REPORT_B: u8 = 0x02;
const CMD_HANDSHAKE: u8 = 0x81;
const CMD_GET_FIRMWARE: u8 = 0x86;
const CMD_LCD_CONTROL: u8 = 0x0C;
const CMD_SEND_JPEG: u8 = 0x0E;
const CMD_LCD_AVAILABLE: u8 = 0x17;
const B_SIZE: usize = 1024;
const B_HEADER: usize = 11;

fn device_name(vid: u16, pid: u16) -> &'static str {
    match (vid, pid) {
        (0x0416, 0x7398) => "HydroShift LCD (original)",
        (0x0416, 0x7399) => "HydroShift LCD RGB (original)",
        (0x0416, 0x739A) => "HydroShift LCD TL (original)",
        (0x0416, 0x7391) => "Galahad II LCD",
        (0x0416, 0x7395) => "Galahad II Vision",
        (0x0416, 0x8040) => "Lian Li wireless dongle (TX)",
        (0x0416, 0x8041) => "Lian Li wireless dongle (RX)",
        (0x1CBE, 0x0005) => "UNI FAN SL V3 LCD",
        (0x1CBE, 0xA034) => "HydroShift II LCD-S",
        (0x0416, _) => "unknown device with the Lian Li / Nuvoton USB id",
        (0x1CBE, _) => "unknown Lian Li LCD device",
        (0x0CF2, _) => "Lian Li UNI HUB / controller",
        (0x1A86, _) => "Lian Li controller (WCH chip)",
        _ => "unknown",
    }
}

fn is_aio_lcd(vid: u16, pid: u16) -> bool {
    vid == 0x0416 && matches!(pid, 0x7391 | 0x7395 | 0x7398 | 0x7399 | 0x739A)
}

/// The log: friendly lines go to the screen and the file, raw details to the file only.
struct Log {
    text: String,
    hide: Vec<String>,
}

impl Log {
    fn new() -> Self {
        let mut hide = Vec::new();
        for key in ["COMPUTERNAME", "USERNAME", "USERDOMAIN"] {
            if let Ok(v) = std::env::var(key) {
                if v.len() >= 2 && !v.eq_ignore_ascii_case("WORKGROUP") && !hide.contains(&v) {
                    hide.push(v);
                }
            }
        }
        Self { text: String::new(), hide }
    }
    fn clean(&self, s: &str) -> String {
        let mut out = s.to_string();
        for word in &self.hide {
            out = replace_ignore_case(&out, word, "<hidden>");
        }
        out
    }
    fn say(&mut self, s: impl AsRef<str>) {
        let s = self.clean(s.as_ref());
        println!("{s}");
        self.text.push_str(&s);
        self.text.push_str("\r\n");
    }
    fn note(&mut self, s: impl AsRef<str>) {
        let s = self.clean(s.as_ref());
        self.text.push_str(&s);
        self.text.push_str("\r\n");
    }
}

fn replace_ignore_case(text: &str, word: &str, with: &str) -> String {
    let lower_text = text.to_ascii_lowercase();
    let lower_word = word.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(pos) = lower_text[i..].find(&lower_word) {
        let at = i + pos;
        out.push_str(&text[i..at]);
        out.push_str(with);
        i = at + word.len();
    }
    out.push_str(&text[i..]);
    out
}

fn hex(b: &[u8], max: usize) -> String {
    let mut s: String = b.iter().take(max).map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ");
    if b.len() > max {
        s.push_str(&format!(" … (+{} bytes)", b.len() - max));
    }
    s
}

struct Ui {
    auto: bool,
}

impl Ui {
    fn ask(&self, log: &mut Log, prompt: &str, default: &str) -> String {
        if self.auto {
            log.note(format!("{prompt} [auto: {default}]"));
            return default.to_string();
        }
        print!("{prompt} ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let _ = io::stdin().lock().read_line(&mut line);
        let answer = line.trim().to_string();
        log.note(format!("{prompt} -> {answer}"));
        answer
    }
    fn pause(&self, msg: &str) {
        if self.auto {
            return;
        }
        print!("{msg}");
        let _ = io::stdout().flush();
        let mut line = String::new();
        let _ = io::stdin().lock().read_line(&mut line);
    }
}

fn run_text(cmd: &str, args: &[&str]) -> String {
    match Command::new(cmd).args(args).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(e) => format!("(could not run {cmd}: {e})"),
    }
}

fn windows_version() -> String {
    run_text("cmd", &["/c", "ver"]).trim().to_string()
}

/// Running programs that may also talk to Lian Li devices.
fn lian_li_programs() -> (Vec<String>, Vec<String>) {
    let list = run_text("tasklist", &["/fo", "csv", "/nh"]);
    let mut blocking = Vec::new();
    let mut other = Vec::new();
    for line in list.lines() {
        let name = line.split(',').next().unwrap_or("").trim_matches('"').to_string();
        let l = name.to_ascii_lowercase();
        if l.contains("l-connect") || l.contains("lconnect") || l.contains("lianli") || l.contains("lian li") || l.contains("hydroshift") {
            if !blocking.contains(&name) {
                blocking.push(name);
            }
        } else if l.contains("signalrgb") || l.contains("openrgb") || l.starts_with("vane") || l.contains("fancontrol") {
            if !other.contains(&name) {
                other.push(name);
            }
        }
    }
    (blocking, other)
}

fn pnp_list() -> Vec<String> {
    let script = "Get-CimInstance Win32_PnPEntity | Where-Object { $_.PNPDeviceID -match 'VID_(0416|1CBE|0CF2|1A86)' } | Sort-Object PNPDeviceID | ForEach-Object { '{0} | {1} | class={2} | driver={3} | status={4}' -f $_.PNPDeviceID, $_.Name, $_.PNPClass, $_.Service, $_.Status }";
    run_text("powershell", &["-NoProfile", "-NonInteractive", "-Command", script])
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

struct HidEntry {
    path: CString,
    vid: u16,
    pid: u16,
    release: u16,
    manufacturer: String,
    product: String,
    usage_page: u16,
    usage: u16,
    interface: i32,
}

fn a_command(dev: &HidDevice, cmd: u8) -> Result<usize, String> {
    let mut p = [0u8; 64];
    p[0] = REPORT_A;
    p[1] = cmd;
    dev.write(&p).map_err(|e| e.to_string())
}

fn b_packets(cmd: u8, data: &[u8]) -> Vec<Vec<u8>> {
    let max = B_SIZE - B_HEADER;
    let total = data.len() as u32;
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut num = 0u32;
    loop {
        let len = (data.len() - offset).min(max);
        let mut p = vec![0u8; B_SIZE];
        p[0] = REPORT_B;
        p[1] = cmd;
        p[2..6].copy_from_slice(&total.to_be_bytes());
        p[6] = (num >> 16) as u8;
        p[7] = (num >> 8) as u8;
        p[8] = num as u8;
        p[9] = (len >> 8) as u8;
        p[10] = len as u8;
        p[B_HEADER..B_HEADER + len].copy_from_slice(&data[offset..offset + len]);
        out.push(p);
        offset += len;
        num += 1;
        if offset >= data.len() {
            break;
        }
    }
    out
}

/// Reads input reports for up to `ms`, logging each; stops early on a reply to `stop_on`.
fn read_reports(dev: &HidDevice, ms: u64, stop_on: Option<u8>, log: &mut Log, label: &str) -> Vec<Vec<u8>> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    let mut out = Vec::new();
    while Instant::now() < deadline && out.len() < 64 {
        let left = deadline.saturating_duration_since(Instant::now()).as_millis().clamp(1, 100) as i32;
        let mut buf = [0u8; 1100];
        match dev.read_timeout(&mut buf, left) {
            Ok(0) => continue,
            Ok(n) => {
                let r = buf[..n].to_vec();
                log.note(format!("    {label}: read {n} B: {}", hex(&r, 48)));
                let hit = stop_on.is_some_and(|c| n >= 2 && r[1] == c);
                out.push(r);
                if hit {
                    break;
                }
            }
            Err(e) => {
                log.note(format!("    {label}: read error: {e}"));
                break;
            }
        }
    }
    out
}

fn a_text(r: &[u8]) -> String {
    if r.len() < 6 {
        return String::new();
    }
    let len = r[5] as usize;
    let end = (6 + len).min(r.len());
    String::from_utf8_lossy(&r[6..end]).trim_end_matches('\0').to_string()
}

fn parse_firmware(fw: &str) -> Option<(u32, u32)> {
    for seg in fw.rsplit(',') {
        let s = seg.trim().trim_start_matches(|c: char| !c.is_ascii_digit());
        let mut parts = s.split('.');
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            if let (Ok(a), Ok(b)) = (a.parse(), b.parse()) {
                return Some((a, b));
            }
        }
    }
    None
}

fn test_picture() -> Vec<u8> {
    let mut img = image::RgbImage::new(480, 480);
    for (x, y, p) in img.enumerate_pixels_mut() {
        let colour = match (x < 240, y < 240) {
            (true, true) => [230, 40, 40],     // top-left red
            (false, true) => [40, 200, 70],    // top-right green
            (true, false) => [40, 90, 230],    // bottom-left blue
            (false, false) => [245, 245, 245], // bottom-right white
        };
        let dx = x as i32 - 240;
        let dy = y as i32 - 240;
        let r2 = dx * dx + dy * dy;
        let line = dx.abs() < 4 || dy.abs() < 4 || (r2 > 200 * 200 && r2 < 210 * 210);
        *p = image::Rgb(if line { [0, 0, 0] } else { colour });
    }
    let mut out = Vec::new();
    let _ = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&img);
    out
}

/// Firmware, status and screen-free check on one HID path. Returns its JSON result.
fn probe_aio(api: &HidApi, e: &HidEntry, log: &mut Log) -> Value {
    let mut r = json!({ "pid": format!("{:04X}", e.pid), "usage_page": format!("{:04X}", e.usage_page), "interface": e.interface });
    let dev = match api.open_path(&e.path) {
        Ok(d) => d,
        Err(err) => {
            log.say(format!("   Could not open this part of the cooler: {err}"));
            r["open_error"] = json!(err.to_string());
            return r;
        }
    };
    // Drain anything queued.
    read_reports(&dev, 300, None, log, "drain");

    // Firmware: version reply, then date reply.
    let mut firmware = String::new();
    let mut date = String::new();
    for attempt in 1..=5 {
        log.note(format!("  firmware read attempt {attempt}"));
        match a_command(&dev, CMD_GET_FIRMWARE) {
            Ok(n) => log.note(format!("    wrote A 0x86 ({n} B)")),
            Err(err) => {
                log.note(format!("    write A 0x86 failed: {err}"));
                r["a_write_error"] = json!(err);
                break;
            }
        }
        let got = read_reports(&dev, 3000, Some(CMD_GET_FIRMWARE), log, "fw");
        if let Some(v) = got.iter().find(|x| x.len() >= 2 && x[1] == CMD_GET_FIRMWARE) {
            firmware = a_text(v);
            let more = read_reports(&dev, 1500, Some(CMD_GET_FIRMWARE), log, "fw-date");
            if let Some(d) = more.iter().find(|x| x.len() >= 2 && x[1] == CMD_GET_FIRMWARE) {
                date = a_text(d);
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(1500));
    }
    if firmware.is_empty() {
        log.say("   No firmware reply on this part.");
    } else {
        log.say(format!("   Firmware: {firmware}{}", if date.is_empty() { String::new() } else { format!("  (date {date})") }));
    }
    r["firmware"] = json!(firmware);
    r["firmware_date"] = json!(date);
    r["firmware_parsed"] = json!(parse_firmware(&firmware).map(|(a, b)| format!("{a}.{b}")));

    // Status: fan/pump RPM and coolant temperature.
    if a_command(&dev, CMD_HANDSHAKE).is_ok() {
        let got = read_reports(&dev, 2000, Some(CMD_HANDSHAKE), log, "status");
        if let Some(h) = got.iter().find(|x| x.len() >= 10 && x[1] == CMD_HANDSHAKE && x[5] >= 4) {
            let d = &h[6..];
            let len = h[5] as usize;
            let fan = u16::from_be_bytes([d[0], d[1]]);
            let pump = u16::from_be_bytes([d[2], d[3]]);
            let temp_ok = len >= 5 && d[4] != 0;
            let temp = if len >= 7 { d[5] as f32 + (d[6] % 10) as f32 / 10.0 } else { 0.0 };
            log.say(format!("   Fans {fan} RPM, pump {pump} RPM, coolant {}", if temp_ok { format!("{temp:.1} °C") } else { "temperature not reported".into() }));
            r["status"] = json!({ "fan_rpm": fan, "pump_rpm": pump, "temp_valid": temp_ok, "coolant_c": temp, "raw": hex(h, 24) });
        } else {
            log.say("   No status reply.");
        }
    }

    // Is the screen free for a PC picture?
    let pkt = b_packets(CMD_LCD_AVAILABLE, &[]);
    match dev.write(&pkt[0]) {
        Ok(n) => {
            log.note(format!("    wrote B 0x17 ({n} B)"));
            let got = read_reports(&dev, 1500, Some(CMD_LCD_AVAILABLE), log, "lcd-available");
            if let Some(a) = got.iter().find(|x| x.len() > B_HEADER && x[1] == CMD_LCD_AVAILABLE) {
                let len = (a[9] as usize) << 8 | a[10] as usize;
                r["lcd_available"] = json!(len == 1 && a[B_HEADER] == 0);
                r["lcd_available_raw"] = json!(hex(a, 16));
            } else {
                r["lcd_available"] = json!(null);
            }
        }
        Err(err) => {
            log.say(format!("   The screen part did not accept a message: {err}"));
            r["b_write_error"] = json!(err.to_string());
        }
    }

    r
}

/// Screen test on the part that accepted picture messages, only with a yes.
fn screen_session(api: &HidApi, e: &HidEntry, ui: &Ui, log: &mut Log, picture: &[u8]) -> Value {
    log.say("");
    log.say("   Screen test: Vane Probe can show a test picture on the cooler screen for");
    log.say("   about 10 seconds. It doesn't change pump or fan speeds.");
    let yes = ui.ask(log, "   Show the test picture now? (y/n):", "n").to_ascii_lowercase().starts_with('y');
    if !yes {
        return json!({ "ran": false });
    }
    let dev = match api.open_path(&e.path) {
        Ok(d) => d,
        Err(err) => return json!({ "ran": false, "open_error": err.to_string() }),
    };
    let mut tests = Vec::new();
    for (round, slow) in [(1, false), (2, true)] {
        let mut t = screen_test(&dev, picture, slow, log);
        log.say("");
        log.say("   Look at the cooler screen. Which colour is in its TOP-LEFT corner?");
        let seen = ui.ask(log, "   r = red, g = green, b = blue, w = white, n = no test picture showed:", "n").to_ascii_lowercase();
        let seen = seen.chars().next().unwrap_or('n');
        t["round"] = json!(round);
        t["top_left_seen"] = json!(match seen { 'r' => "red", 'g' => "green", 'b' => "blue", 'w' => "white", _ => "nothing" });
        tests.push(t);
        if seen != 'n' {
            break;
        }
        if round == 1 {
            log.say("   Trying once more with a slower start…");
        }
    }
    // Hand the screen back to the cooler's own display.
    let restore = b_packets(CMD_LCD_CONTROL, &[0, 80, 0, 0, 0, 0, 0, 24]);
    let _ = dev.write(&restore[0]);
    read_reports(&dev, 800, Some(CMD_LCD_CONTROL), log, "restore");
    json!({ "ran": true, "interface": e.interface, "usage_page": format!("{:04X}", e.usage_page), "rounds": tests })
}

fn screen_test(dev: &HidDevice, picture: &[u8], slow: bool, log: &mut Log) -> Value {
    log.say(if slow { "   Sending the test picture (slow start)…" } else { "   Sending the test picture for 10 seconds…" });
    // Mode 1 = picture from the PC, brightness 80, rotation 0, 24 fps.
    let control = b_packets(CMD_LCD_CONTROL, &[1, 80, 0, 0, 0, 0, 0, 24]);
    let control_result = dev.write(&control[0]).map(|n| n.to_string()).unwrap_or_else(|e| format!("error: {e}"));
    log.note(format!("    LCD control (mode 1) write: {control_result}"));
    let acks = read_reports(dev, 1000, Some(CMD_LCD_CONTROL), log, "control-ack");
    if slow {
        std::thread::sleep(Duration::from_secs(3));
    }
    let packets = b_packets(CMD_SEND_JPEG, picture);
    let start = Instant::now();
    let (mut frames, mut errors) = (0u32, 0u32);
    let mut first_error = String::new();
    let mut ack_samples = Vec::new();
    while start.elapsed() < Duration::from_secs(10) {
        let mut ok = true;
        for p in &packets {
            if let Err(e) = dev.write(p) {
                errors += 1;
                if first_error.is_empty() {
                    first_error = e.to_string();
                }
                ok = false;
                break;
            }
        }
        if ok {
            frames += 1;
        }
        let ack = read_reports(dev, if slow { 150 } else { 40 }, Some(CMD_SEND_JPEG), log, "frame-ack");
        if ack_samples.len() < 4 {
            if let Some(a) = ack.last() {
                ack_samples.push(hex(a, 16));
            }
        }
        if errors >= 5 {
            break;
        }
        std::thread::sleep(Duration::from_millis(if slow { 200 } else { 60 }));
    }
    log.say(format!("   Sent {frames} pictures, {errors} failed sends."));
    json!({
        "slow_start": slow,
        "control_write": control_result,
        "control_ack": acks.last().map(|a| hex(a, 16)),
        "packets_per_picture": packets.len(),
        "picture_bytes": picture.len(),
        "frames_sent": frames,
        "write_errors": errors,
        "first_error": first_error,
        "ack_samples": ack_samples,
    })
}

fn output_folder(args: &[String]) -> PathBuf {
    if let Some(i) = args.iter().position(|a| a == "--out") {
        if let Some(p) = args.get(i + 1) {
            return PathBuf::from(p);
        }
    }
    dirs::desktop_dir()
        .filter(|d| d.is_dir())
        .or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn save_zip(path: &PathBuf, log: &str, summary: &str, picture: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut z = zip::ZipWriter::new(file);
    let opt = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in [("probe-log.txt", log.as_bytes()), ("probe.json", summary.as_bytes()), ("test-picture.jpg", picture)] {
        z.start_file(name, opt).map_err(|e| e.to_string())?;
        z.write_all(data).map_err(|e| e.to_string())?;
    }
    z.finish().map_err(|e| e.to_string())?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let ui = Ui { auto: args.iter().any(|a| a == "--auto") };
    let mut log = Log::new();
    let picture = test_picture();
    let mut summary = json!({ "probe_version": VERSION });

    log.say(format!("Vane Probe {VERSION}"));
    log.say("Checks your Lian Li cooler and fans so Vane can support them.");
    log.say("It saves one zip file on your Desktop. Nothing is sent anywhere.");
    log.say("");
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    let win = windows_version();
    log.note(format!("Date: {now}"));
    log.note(format!("Windows: {win}"));
    summary["windows"] = json!(win);

    // 1. Other Lian Li software.
    log.say("[1/4] Checking for L-Connect…");
    let mut tries = 0;
    loop {
        let (blocking, other) = lian_li_programs();
        summary["other_programs"] = json!(other);
        if !other.is_empty() {
            log.note(format!("Other fan/RGB programs running: {}", other.join(", ")));
        }
        if blocking.is_empty() {
            log.say("   L-Connect is closed. Good.");
            summary["lconnect_running"] = json!(false);
            break;
        }
        summary["lconnect_running"] = json!(blocking.clone());
        log.say(format!("   Still running: {}", blocking.join(", ")));
        tries += 1;
        if ui.auto || tries > 3 {
            log.say("   Carrying on with it running (results may be less complete).");
            break;
        }
        log.say("   Please close L-Connect completely: right-click its icon near the clock");
        log.say("   (bottom right) and choose Exit/Quit. Then press Enter here.");
        ui.pause("   Press Enter when it's closed… ");
    }

    // 2. Windows device list.
    log.say("[2/4] Listing Lian Li devices Windows knows about…");
    let pnp = pnp_list();
    if pnp.is_empty() {
        log.say("   Windows lists no Lian Li USB devices.");
    } else {
        log.say(format!("   Found {} Lian Li USB entries (details go in the log).", pnp.len()));
    }
    for l in &pnp {
        log.note(format!("   PnP: {l}"));
    }
    summary["pnp"] = json!(pnp.iter().map(|l| log.clean(l)).collect::<Vec<_>>());

    // 3. HID details.
    log.say("[3/4] Reading device details…");
    let api = match HidApi::new() {
        Ok(a) => Some(a),
        Err(e) => {
            log.say(format!("   Could not start the HID reader: {e}"));
            None
        }
    };
    let mut entries = Vec::new();
    if let Some(api) = &api {
        for d in api.device_list() {
            if !LIAN_LI_VIDS.contains(&d.vendor_id()) {
                continue;
            }
            entries.push(HidEntry {
                path: d.path().to_owned(),
                vid: d.vendor_id(),
                pid: d.product_id(),
                release: d.release_number(),
                manufacturer: d.manufacturer_string().unwrap_or("").to_string(),
                product: d.product_string().unwrap_or("").to_string(),
                usage_page: d.usage_page(),
                usage: d.usage(),
                interface: d.interface_number(),
            });
        }
    }
    let mut hid_json = Vec::new();
    for e in &entries {
        log.say(format!(
            "   {:04X}:{:04X}  {}  — \"{}\" (interface {}, usage page {:04X})",
            e.vid, e.pid, device_name(e.vid, e.pid), e.product, e.interface, e.usage_page
        ));
        let mut j = json!({
            "vid": format!("{:04X}", e.vid), "pid": format!("{:04X}", e.pid),
            "name": device_name(e.vid, e.pid), "product": e.product, "manufacturer": e.manufacturer,
            "release": format!("{:04X}", e.release), "usage_page": format!("{:04X}", e.usage_page),
            "usage": format!("{:04X}", e.usage), "interface": e.interface,
            "path": log.clean(&e.path.to_string_lossy()),
        });
        if !DO_NOT_OPEN.contains(&(e.vid, e.pid)) {
            if let Some(api) = &api {
                match api.open_path(&e.path) {
                    Ok(dev) => {
                        let mut buf = [0u8; 4096];
                        match dev.get_report_descriptor(&mut buf) {
                            Ok(n) => {
                                j["report_descriptor"] = json!(hex(&buf[..n], 4096));
                                log.note(format!("     report descriptor ({n} B): {}", hex(&buf[..n], 4096)));
                            }
                            Err(err) => j["report_descriptor_error"] = json!(err.to_string()),
                        }
                    }
                    Err(err) => j["open_error"] = json!(err.to_string()),
                }
            }
        }
        hid_json.push(j);
    }
    if entries.is_empty() {
        log.say("   No Lian Li HID devices found.");
    }
    summary["hid"] = json!(hid_json);

    // 4. Original HydroShift LCD / Galahad II LCD.
    log.say("[4/4] Checking the cooler…");
    let mut aio = Vec::new();
    let targets: Vec<&HidEntry> = entries.iter().filter(|e| is_aio_lcd(e.vid, e.pid)).collect();
    if targets.is_empty() {
        log.say("   No original HydroShift LCD or Galahad II LCD found.");
    } else if let Some(api) = &api {
        let mut picture_part: Option<&HidEntry> = None;
        let mut fallback: Option<&HidEntry> = None;
        for &e in targets.iter() {
            log.say(format!("   {} — part {} (usage page {:04X})", device_name(e.vid, e.pid), e.interface, e.usage_page));
            let r = probe_aio(api, e, &mut log);
            let b_ok = r.get("b_write_error").is_none() && r.get("open_error").is_none();
            if b_ok && r.get("lcd_available").is_some_and(|v| !v.is_null()) && picture_part.is_none() {
                picture_part = Some(e);
            }
            if b_ok && fallback.is_none() {
                fallback = Some(e);
            }
            aio.push(r);
        }
        match picture_part.or(fallback) {
            Some(e) => summary["screen_test"] = screen_session(api, e, &ui, &mut log, &picture),
            None => {
                log.say("   No part of the cooler accepted picture messages, so the screen test is skipped.");
                summary["screen_test"] = json!({ "ran": false, "reason": "no part accepted B reports" });
            }
        }
    }
    summary["aio"] = json!(aio);

    // Save.
    let file_name = format!("vane-probe-{}.zip", chrono::Local::now().format("%Y-%m-%d-%H%M"));
    let path = output_folder(&args).join(&file_name);
    let summary_text = log.clean(&serde_json::to_string_pretty(&summary).unwrap_or_default());
    log.say("");
    match save_zip(&path, &log.text.clone(), &summary_text, &picture) {
        Ok(()) => {
            log.say(format!("Done. Saved {file_name}"));
            log.say("Please send that file back. It has no PC name, user name or passwords in it.");
            if !ui.auto {
                let _ = Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
            } else {
                println!("Saved to {}", path.display());
            }
        }
        Err(e) => log.say(format!("Could not save the zip: {e}")),
    }
    log.say("If you closed L-Connect, you can open it again now.");
    ui.pause("\nPress Enter to close… ");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b_packets_match_lian_li_linux_layout() {
        let data: Vec<u8> = (0..2500u32).map(|i| i as u8).collect();
        let p = b_packets(CMD_SEND_JPEG, &data);
        assert_eq!(p.len(), 3); // 1013 + 1013 + 474
        for (i, pk) in p.iter().enumerate() {
            assert_eq!(pk.len(), 1024);
            assert_eq!(&pk[..6], &[0x02, 0x0E, 0, 0, 0x09, 0xC4]); // total 2500
            assert_eq!(&pk[6..9], &[0, 0, i as u8]);
        }
        assert_eq!(&p[0][9..11], &[0x03, 0xF5]); // 1013
        assert_eq!(&p[2][9..11], &[0x01, 0xDA]); // 474
        assert_eq!(p[1][11], data[1013]);
        let empty = b_packets(CMD_LCD_AVAILABLE, &[]);
        assert_eq!(empty.len(), 1);
        assert_eq!(&empty[0][..11], &[0x02, 0x17, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn firmware_text_and_version() {
        assert_eq!(a_text(&[1, 0x86, 0, 0, 0, 4, b'1', b'.', b'7', 0]), "1.7");
        assert_eq!(parse_firmware("N9,01,HS,SQ,HydroShift,V3.0C.013,1.3"), Some((1, 3)));
        assert_eq!(parse_firmware("V1.2"), Some((1, 2)));
    }

    #[test]
    fn hides_names() {
        assert_eq!(replace_ignore_case("C:\\Users\\Alex\\x alex", "ALEX", "<hidden>"), "C:\\Users\\<hidden>\\x <hidden>");
        assert!(!test_picture().is_empty());
    }
}
