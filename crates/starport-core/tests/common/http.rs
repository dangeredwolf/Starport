//! Just enough of HTTP to make up servers that misbehave.

#![allow(dead_code)]

use std::{
    collections::{BTreeMap, HashMap},
    io::Cursor,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        self.query.contains_key(name)
    }

    pub fn has_condition(&self) -> bool {
        self.headers.contains_key("if-none-match") || self.headers.contains_key("if-match")
    }

    /// Without the contents of the query, to see what was asked in which order.
    pub fn summary(&self) -> String {
        let names: Vec<_> = self.query.keys().map(String::as_str).collect();
        format!("{} {} {}", self.method, self.path, names.join("&")).trim_end().to_owned()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

pub fn answer(status: u16, body: impl Into<Vec<u8>>) -> Answer {
    Answer { status, headers: vec![], body: body.into() }
}

pub async fn receive(stream: &mut BufReader<impl AsyncRead + Unpin>) -> Option<Request> {
    let mut lines = vec![];
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.ok().filter(|length| *length > 0)?;
        match line.trim_end() {
            "" => break,
            line => lines.push(line.to_owned()),
        }
    }
    let mut first = lines[0].split(' ');
    let (method, target) = (first.next()?, first.next()?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query.split('&').filter(|pair| !pair.is_empty()).map(|pair| {
        let (name, value) = pair.split_once('=').unwrap();
        (name.to_owned(), value.replace("%2F", "/").replace("%20", " "))
    });
    let headers = lines[1..].iter().filter_map(|line| line.split_once(": "));
    let mut request = Request {
        method: method.into(),
        path: path.into(),
        query: query.collect(),
        headers: headers.map(|(name, value)| (name.to_lowercase(), value.to_owned())).collect(),
        body: vec![],
    };
    request.body = vec![0; request.header("content-length").parse().unwrap_or(0)];
    stream.read_exact(&mut request.body).await.ok()?;
    Some(request)
}

/// Returns whether that was possible.
pub async fn respond(
    stream: &mut BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    request: &Request,
    answer: &Answer,
) -> bool {
    let mut head = format!("HTTP/1.1 {} Whatever\r\n", answer.status);
    for (name, value) in &answer.headers {
        head += &format!("{name}: {value}\r\n");
    }
    if request.method != "HEAD" {
        head += &format!("content-length: {}\r\n", answer.body.len());
    }
    let mut message = (head + "\r\n").into_bytes();
    if request.method != "HEAD" {
        message.extend_from_slice(&answer.body);
    }
    stream.write_all(&message).await.is_ok()
}

pub enum Quirk {
    /// None of this one's business.
    Nothing,
    Instead(Answer),
    /// Does what it was asked, but the connection breaks before it can say so.
    Unheard,
    /// Does what it was asked, but the connection breaks after this many bytes of the body.
    Short(usize),
    /// Does nothing, and never says anything either.
    Silence,
    /// Hangs up after answering, without a warning.
    HangUp,
    /// Somebody else replaces a file just before.
    Change(&'static str, String),
}

/// What a made-up server has, and does with it when it is well-behaved.
pub trait Storage: Send + 'static {
    fn perform(&mut self, request: &Request) -> Answer;
    fn put(&mut self, path: &str, contents: &str);
    /// All that there have been.
    fn requests(&mut self) -> &mut Vec<Request>;

    /// How many bytes of the next upload arrive before the connection breaks, if it is to.
    fn cut(&self) -> Option<usize> {
        None
    }

    /// The beginning of an upload that was cut.
    fn keep_start(&mut self, _path: String, _start: Vec<u8>) {}
}

/// Returns its port. `quirks` also gets to know how many requests there have been before.
pub async fn serve<S: Storage>(
    state: Arc<Mutex<S>>,
    quirks: impl Fn(usize, &Request) -> Quirk + Send + Sync + 'static,
) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let quirks = Arc::new(quirks);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(converse(stream, state.clone(), quirks.clone()));
        }
    });
    port
}

async fn converse<S: Storage>(
    stream: TcpStream,
    state: Arc<Mutex<S>>,
    quirks: Arc<impl Fn(usize, &Request) -> Quirk>,
) {
    let mut stream = BufReader::new(stream);
    loop {
        let cut = state.lock().unwrap().cut();
        if let Some(length) = cut
            && stream.fill_buf().await.is_ok_and(|start| start.starts_with(b"PUT "))
        {
            if let Some((path, start)) = receive_start(&mut stream, length).await {
                state.lock().unwrap().keep_start(path, start);
            }
            return;
        }
        let Some(request) = receive(&mut stream).await else { return };
        let mut is_silent = false;
        let mut short = None;
        let (answer, stays) = {
            let mut state = state.lock().unwrap();
            let before = state.requests().len();
            state.requests().push(request.clone());
            match quirks(before, &request) {
                Quirk::Nothing => (state.perform(&request), true),
                Quirk::Instead(answer) => (answer, true),
                Quirk::HangUp => (state.perform(&request), false),
                Quirk::Change(path, contents) => {
                    state.put(path, &contents);
                    (state.perform(&request), true)
                }
                Quirk::Unheard => {
                    state.perform(&request);
                    return;
                }
                Quirk::Short(length) => {
                    short = Some(length);
                    (state.perform(&request), false)
                }
                Quirk::Silence => {
                    is_silent = true;
                    (Answer::default(), false)
                }
            }
        };
        if is_silent {
            return std::future::pending().await;
        }
        if let Some(length) = short {
            let mut whole = BufReader::new(Cursor::new(vec![]));
            respond(&mut whole, &request, &answer).await;
            let mut message = whole.into_inner().into_inner();
            message.truncate(message.len() - answer.body.len() + length);
            let _ = stream.write_all(&message).await;
            return;
        }
        if !respond(&mut stream, &request, &answer).await || !stays {
            return;
        }
    }
}

/// The beginning of a file, as a server has it that writes what it gets right away.
async fn receive_start(
    stream: &mut BufReader<TcpStream>,
    length: usize,
) -> Option<(String, Vec<u8>)> {
    let mut path = None;
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.ok()?;
        if line.trim_end().is_empty() {
            break;
        }
        path = path.or(line.split(' ').nth(1).map(ToOwned::to_owned));
    }
    let mut start = vec![0; length];
    stream.read_exact(&mut start).await.ok()?;
    Some((path?, start))
}

pub fn tag(contents: &[u8]) -> String {
    let sum = contents.iter().fold(7u64, |sum, byte| sum.wrapping_mul(31) + u64::from(*byte));
    format!("\"{sum:x}\"")
}
