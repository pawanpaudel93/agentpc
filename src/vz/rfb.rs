//! A small VNC (RFB 3.8) client for a macOS VM's own VNC server: agentpc's screenshots, and the
//! keystrokes that drive Recovery during an image build.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

const RAW: i32 = 0;
const DESKTOP_SIZE: i32 = -223;
const LAST_RECT: i32 = -224;
const CURSOR: i32 = -239;

/// The largest display side it accepts, so a bad size can't ask for all memory.
const MAX_SIDE: u16 = 8192;

pub struct Client {
    stream: TcpStream,
    width: u16,
    height: u16,
    format: Format,
}

/// How the server lays out a 32-bit pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Format {
    big_endian: bool,
    red: u8,
    green: u8,
    blue: u8,
}

impl Format {
    fn parse(p: &[u8]) -> Result<Self> {
        let max = |i: usize| u16::from_be_bytes([p[i], p[i + 1]]);
        ensure!(
            p[0] == 32 && p[3] != 0 && [max(4), max(6), max(8)] == [255; 3],
            "unsupported pixel format ({} bits per pixel)",
            p[0]
        );
        ensure!(
            p[10..13].iter().all(|s| *s <= 24),
            "unsupported pixel format (shifts {:?})",
            &p[10..13]
        );
        Ok(Self {
            big_endian: p[2] != 0,
            red: p[10],
            green: p[11],
            blue: p[12],
        })
    }

    fn rgb(self, px: [u8; 4]) -> [u8; 3] {
        let v = if self.big_endian {
            u32::from_be_bytes(px)
        } else {
            u32::from_le_bytes(px)
        };
        [self.red, self.green, self.blue].map(|shift| (v >> shift) as u8)
    }
}

/// X11 names for keys that are not the character they type.
pub mod key {
    pub const RETURN: u32 = 0xff0d;
    pub const RIGHT: u32 = 0xff53;
    pub const SHIFT: u32 = 0xffe1;
    /// Command: Apple's server takes Alt for it.
    pub const COMMAND: u32 = 0xffe9;
    /// The same key on QEMU's server: its keyboard's Windows key.
    pub const SUPER: u32 = 0xffeb;
}

/// How long the server may take to answer.
const LIMIT: Duration = Duration::from_secs(10);

/// Keep a silent client on the server on `port` from now on, starting with the connection
/// `first`. On macOS 27.0 Apple's server crashes, and the VM with it, when a client comes after
/// about a minute without any.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn hold(first: TcpStream, port: u16, password: String) {
    std::thread::spawn(move || {
        let mut client = Client::over(first, &password);
        let mut told = false;
        loop {
            match client.and_then(Client::wait) {
                Ok(()) => told = false,
                Err(e) if !told => {
                    crate::log!("no lasting connection to the VM's VNC server ({e:#}); retrying");
                    told = true;
                }
                Err(_) => {}
            }
            std::thread::sleep(Duration::from_secs(1));
            client = Client::connect(port, &password);
        }
    });
}

impl Client {
    pub fn connect(port: u16, password: &str) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), LIMIT)
            .context("connect to the VM's VNC server")?;
        Self::over(stream, password)
    }

    fn over(stream: TcpStream, password: &str) -> Result<Self> {
        let limit = LIMIT;
        stream.set_read_timeout(Some(limit))?;
        stream.set_write_timeout(Some(limit))?;
        let _ = stream.set_nodelay(true);
        let mut c = Self {
            stream,
            width: 0,
            height: 0,
            format: Format {
                big_endian: false,
                red: 16,
                green: 8,
                blue: 0,
            },
        };
        c.handshake(password).context("VNC handshake")?;
        Ok(c)
    }

    fn handshake(&mut self, password: &str) -> Result<()> {
        let version: [u8; 12] = self.read()?;
        ensure!(version.starts_with(b"RFB "), "not a VNC server");
        self.stream.write_all(b"RFB 003.008\n")?;
        let [n] = self.read()?;
        if n == 0 {
            bail!("refused: {}", self.reason());
        }
        let types = self.read_vec(n.into())?;
        // 2: VNC password, 1: none.
        if types.contains(&2) {
            self.stream.write_all(&[2])?;
            let challenge: [u8; 16] = self.read()?;
            self.stream.write_all(&respond(challenge, password))?;
        } else if types.contains(&1) {
            self.stream.write_all(&[1])?;
        } else {
            bail!("no known security type in {types:?}");
        }
        if u32::from_be_bytes(self.read()?) != 0 {
            bail!("the password was refused: {}", self.reason());
        }
        // Shared: the browser viewer stays connected.
        self.stream.write_all(&[1])?;
        let init: [u8; 24] = self.read()?;
        self.resize(
            u16::from_be_bytes([init[0], init[1]]),
            u16::from_be_bytes([init[2], init[3]]),
        )?;
        self.format = Format::parse(&init[4..20])?;
        let name = u32::from_be_bytes([init[20], init[21], init[22], init[23]]);
        self.skip(name.into())?;
        // Apple's server expects a client that knows these pseudo-encodings.
        let encodings = [RAW, DESKTOP_SIZE, CURSOR, LAST_RECT];
        let mut msg = vec![2, 0, 0, encodings.len() as u8];
        msg.extend(encodings.iter().flat_map(|e| e.to_be_bytes()));
        self.stream.write_all(&msg)?;
        Ok(())
    }

    /// Stay connected, ask for nothing and drop what comes, until the server hangs up.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn wait(self) -> Result<()> {
        self.stream.set_read_timeout(None)?;
        // An error here is a hang-up too.
        let _ = std::io::copy(&mut &self.stream, &mut std::io::sink());
        Ok(())
    }

    /// The server's explanation, which older versions don't send.
    fn reason(&mut self) -> String {
        let len = self.read().map_or(0, u32::from_be_bytes).min(1024);
        let text = self.read_vec(len as usize).unwrap_or_default();
        String::from_utf8_lossy(&text).into_owned()
    }

    fn read<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.stream.read_exact(&mut b)?;
        Ok(b)
    }

    fn read_vec(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut b = vec![0; n];
        self.stream.read_exact(&mut b)?;
        Ok(b)
    }

    fn skip(&mut self, n: u64) -> Result<()> {
        let got = std::io::copy(&mut (&self.stream).take(n), &mut std::io::sink())?;
        ensure!(got == n, "the VNC server hung up");
        Ok(())
    }

    fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        ensure!(
            width <= MAX_SIDE && height <= MAX_SIDE,
            "the display is {width}x{height}"
        );
        (self.width, self.height) = (width, height);
        Ok(())
    }

    /// The display now, as PNG.
    pub fn screenshot(&mut self) -> Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut rgb = Vec::new();
        let mut size = (0, 0);
        let mut request = true;
        loop {
            if request {
                let mut msg = vec![3, 0, 0, 0, 0, 0];
                msg.extend(self.width.to_be_bytes());
                msg.extend(self.height.to_be_bytes());
                self.stream.write_all(&msg)?;
                size = (self.width, self.height);
                rgb = vec![0; usize::from(size.0) * usize::from(size.1) * 3];
                request = false;
            }
            ensure!(
                Instant::now() < deadline,
                "the VM's display did not answer in time"
            );
            let [kind] = self.read()?;
            match kind {
                0 => {
                    let drew = self.update(&mut rgb, size)?;
                    // A new size makes what was asked for the wrong picture.
                    if (self.width, self.height) != size {
                        request = true;
                    } else if drew {
                        return png(size, &rgb);
                    }
                }
                1 => {
                    let h: [u8; 5] = self.read()?;
                    self.skip(u64::from(u16::from_be_bytes([h[3], h[4]])) * 6)?;
                }
                2 => {}
                3 => {
                    let h: [u8; 7] = self.read()?;
                    self.skip(u32::from_be_bytes([h[3], h[4], h[5], h[6]]).into())?;
                }
                other => bail!("unknown VNC message {other}"),
            }
        }
    }

    /// Read one FramebufferUpdate into `rgb` (of `size`). Whether it had any pixels.
    fn update(&mut self, rgb: &mut [u8], size: (u16, u16)) -> Result<bool> {
        let h: [u8; 3] = self.read()?;
        let mut drew = false;
        for _ in 0..u16::from_be_bytes([h[1], h[2]]) {
            let h: [u8; 12] = self.read()?;
            let side = |i: usize| u16::from_be_bytes([h[i], h[i + 1]]);
            let (x, y, w, rows) = (side(0), side(2), side(4), side(6));
            match i32::from_be_bytes([h[8], h[9], h[10], h[11]]) {
                RAW => {
                    ensure!(w <= MAX_SIDE, "a {w}-pixel wide update");
                    for row in 0..rows {
                        let line = self.read_vec(usize::from(w) * 4)?;
                        let y = usize::from(y) + usize::from(row);
                        for (i, px) in line.as_chunks::<4>().0.iter().enumerate() {
                            let x = usize::from(x) + i;
                            if x < size.0.into() && y < size.1.into() {
                                let at = (y * usize::from(size.0) + x) * 3;
                                let px = self.format.rgb([px[0], px[1], px[2], px[3]]);
                                rgb[at..at + 3].copy_from_slice(&px);
                            }
                        }
                    }
                    drew |= w > 0 && rows > 0;
                }
                CURSOR => {
                    let (w, rows) = (u64::from(w), u64::from(rows));
                    self.skip(w * rows * 4 + w.div_ceil(8) * rows)?;
                }
                DESKTOP_SIZE => self.resize(w, rows)?,
                LAST_RECT => break,
                other => bail!("unknown VNC encoding {other}"),
            }
        }
        Ok(drew)
    }

    fn key(&mut self, keysym: u32, down: bool) -> Result<()> {
        let mut msg = vec![4, down.into(), 0, 0];
        msg.extend(keysym.to_be_bytes());
        self.stream.write_all(&msg)?;
        std::thread::sleep(Duration::from_millis(40));
        Ok(())
    }

    /// Press keys together: `press(&[key::COMMAND, 'q' as u32])`.
    pub fn press(&mut self, keys: &[u32]) -> Result<()> {
        for k in keys {
            self.key(*k, true)?;
        }
        for k in keys.iter().rev() {
            self.key(*k, false)?;
        }
        Ok(())
    }

    /// Type printable ASCII on a US keyboard.
    pub fn type_text(&mut self, text: &str) -> Result<()> {
        for c in text.chars() {
            let sym = u32::from(c);
            if c.is_ascii_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(c) {
                self.press(&[key::SHIFT, sym])?;
            } else {
                self.press(&[sym])?;
            }
        }
        Ok(())
    }
}

/// VNC authentication: the challenge encrypted with DES, keyed by the password's first eight
/// bytes with the bits of each reversed.
fn respond(mut challenge: [u8; 16], password: &str) -> [u8; 16] {
    for half in challenge.as_chunks_mut::<8>().0 {
        *half = encrypt(first_eight(password), *half);
    }
    challenge
}

/// The file VNC servers read a password from: scrambled, with a key they all know.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn password_file(password: &str) -> [u8; 8] {
    encrypt([23, 82, 107, 6, 35, 78, 88, 7], first_eight(password))
}

fn first_eight(password: &str) -> [u8; 8] {
    let mut bytes = [0; 8];
    for (to, b) in bytes.iter_mut().zip(password.bytes()) {
        *to = b;
    }
    bytes
}

fn encrypt(key: [u8; 8], data: [u8; 8]) -> [u8; 8] {
    use des::cipher::{Block, BlockCipherEncrypt, KeyInit};
    let mut block = Block::<des::Des>::default();
    block.copy_from_slice(&data);
    des::Des::new(&key.map(u8::reverse_bits).into()).encrypt_block(&mut block);
    let mut out = [0; 8];
    out.copy_from_slice(&block);
    out
}

fn png(size: (u16, u16), rgb: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, size.0.into(), size.1.into());
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header()?.write_image_data(rgb)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    #[test]
    fn answers_the_vnc_challenge() {
        // From RFC 6143's scheme: DES-ECB under the bit-reversed key; vectors made with
        // `openssl enc -des-ecb` (key "password" reversed: 0e86ceceeef64e26).
        let challenge: [u8; 16] = std::array::from_fn(|i| i as u8);
        let hex: String = respond(challenge, "password")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hex, VECTOR);
        // Only eight characters count.
        assert_eq!(
            respond(challenge, "password"),
            respond(challenge, "password123")
        );
    }

    /// As `vncpasswd` writes it.
    #[test]
    fn writes_a_password_file() {
        assert_eq!(
            password_file("password"),
            [0xdb, 0xd8, 0x3c, 0xfd, 0x72, 0x7a, 0x14, 0x58]
        );
    }
    const VECTOR: &str = "b866924125c8eebb9debc1db61c538e2";

    #[test]
    fn reads_pixels_in_either_byte_order() {
        let mut p = [32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];
        let f = Format::parse(&p).unwrap();
        assert_eq!(f.rgb([3, 2, 1, 0]), [1, 2, 3]);
        p[2] = 1;
        assert_eq!(Format::parse(&p).unwrap().rgb([0, 1, 2, 3]), [1, 2, 3]);
        p[0] = 16;
        assert!(Format::parse(&p).is_err());
    }

    /// The server's side of a login without a password, for a 1x1 display.
    fn welcome(s: &mut TcpStream) {
        s.write_all(b"RFB 003.008\n").unwrap();
        s.read_exact(&mut [0; 12]).unwrap();
        s.write_all(&[1, 1]).unwrap();
        s.read_exact(&mut [0; 1]).unwrap();
        s.write_all(&[0; 4]).unwrap();
        s.read_exact(&mut [0; 1]).unwrap();
        s.write_all(&[0, 1, 0, 1]).unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .unwrap();
        s.write_all(&[0; 4]).unwrap();
        s.read_exact(&mut [0; 20]).unwrap();
    }

    #[test]
    fn holds_a_silent_connection_and_makes_it_again() {
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let first = TcpStream::connect(("127.0.0.1", port)).unwrap();
        hold(first, port, "secret".into());
        for _ in 0..2 {
            let (mut s, _) = server.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            welcome(&mut s);
            // A bell, which it ignores; then neither a word from it nor its end.
            s.write_all(&[2]).unwrap();
            s.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let e = s.read(&mut [0; 1]).expect_err("it says nothing");
            assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
            // Dropped here: the next round is it coming back.
        }
    }

    /// The server's side of one screenshot of a display that changes its size: the picture is
    /// the one of the new size, put together from its rectangles.
    #[test]
    fn a_screenshot_is_put_together_from_rectangles_at_the_new_size() {
        fn rect(s: &mut TcpStream, at: [u16; 4], encoding: i32, data: &[u8]) {
            for v in at {
                s.write_all(&v.to_be_bytes()).unwrap();
            }
            s.write_all(&encoding.to_be_bytes()).unwrap();
            s.write_all(data).unwrap();
        }
        fn asked(s: &mut TcpStream) -> [u16; 2] {
            let mut m = [0; 10];
            s.read_exact(&mut m).unwrap();
            assert_eq!(
                m[..6],
                [3, 0, 0, 0, 0, 0],
                "the whole display, not a change"
            );
            [[m[6], m[7]], [m[8], m[9]]].map(u16::from_be_bytes)
        }
        let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let serve = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            welcome(&mut s);
            assert_eq!(asked(&mut s), [1, 1]);
            // Old pixels, then the new size: 3x2.
            s.write_all(&[0, 0, 0, 2]).unwrap();
            rect(&mut s, [0, 0, 1, 1], RAW, &[9; 4]);
            rect(&mut s, [0, 0, 3, 2], DESKTOP_SIZE, &[]);
            assert_eq!(asked(&mut s), [3, 2]);
            // A cursor alone is no picture; then the left column and the 2x2 beside it.
            s.write_all(&[0, 0, 0, 1]).unwrap();
            rect(&mut s, [0, 0, 1, 1], CURSOR, &[7; 5]);
            s.write_all(&[0, 0, 0, 2]).unwrap();
            let px = |n: u8| [n + 2, n + 1, n, 0];
            rect(&mut s, [0, 0, 1, 2], RAW, &[px(10), px(20)].concat());
            let right = [px(30), px(40), px(50), px(60)].concat();
            rect(&mut s, [1, 0, 2, 2], RAW, &right);
        });
        let mut c = Client::connect(port, "").unwrap();
        let shot = c.screenshot().unwrap();
        serve.join().unwrap();
        let mut r = png::Decoder::new(std::io::Cursor::new(&shot))
            .read_info()
            .unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (3, 2));
        let want = [10, 30, 40, 20, 50, 60].map(|n: u8| [n, n + 1, n + 2]);
        assert_eq!(buf, want.concat());
    }

    struct Kill(Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Against a real server: QEMU's, whose firmware console echoes what is typed.
    #[test]
    fn screenshots_and_types_into_a_real_vnc_server() {
        let Ok(qemu) = crate::qemu::qemu_bin() else {
            eprintln!("no QEMU here; skipped");
            return;
        };
        let dir = std::env::temp_dir().join(format!("agentpc-rfb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("qmp");
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let _child = Kill(
            Command::new(qemu)
                .args([
                    "-machine",
                    crate::host::Arch::HOST.machine(),
                    "-cpu",
                    "max",
                    "-S",
                    "-nodefaults",
                ])
                .args([
                    "-device",
                    "ramfb",
                    "-device",
                    "qemu-xhci",
                    "-device",
                    "usb-kbd",
                ])
                .args(["-vnc", &format!("127.0.0.1:{},password=on", port - 5900)])
                .args([
                    "-qmp",
                    &format!("unix:{},server=on,wait=off", socket.display()),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let until = Instant::now() + Duration::from_secs(10);
        let mut q = loop {
            match crate::qemu::Qmp::connect_path_until(&socket, until) {
                Ok(q) => break q,
                Err(e) if Instant::now() > until => panic!("{e:#}"),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        q.execute(
            "set_password",
            Some(serde_json::json!({"protocol": "vnc", "password": "Secret12"})),
        )
        .unwrap();
        let err = Client::connect(port, "wrong").err().unwrap();
        assert!(format!("{err:#}").contains("refused"), "{err:#}");
        let mut c = Client::connect(port, "Secret12").unwrap();
        let shot = c.screenshot().unwrap();
        assert!(shot.starts_with(b"\x89PNG"));
        let mut r = png::Decoder::new(std::io::Cursor::new(&shot))
            .read_info()
            .unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!((info.width as u16, info.height as u16), (c.width, c.height));
        c.type_text("Halt -x!").unwrap();
        c.press(&[key::COMMAND, 'q'.into()]).unwrap();
        assert!(c.screenshot().is_ok(), "still in step after input");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
