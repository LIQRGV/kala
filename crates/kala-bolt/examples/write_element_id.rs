//! Release comparison of Bolt write RETURN / link round-trips with `elementId()` and compact summaries.
use kala_bolt::{
    Server, ServerConfig,
    packstream::{Value, decode, encode},
    transport::ListenAddr,
};
use kala_core::{AttrDef, Cardinality, Kind, Schema, ValueType, World};
use std::{
    collections::BTreeMap,
    error::Error,
    io::{Read, Write},
    net::TcpStream,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    )
}

fn s(text: &str) -> Value {
    Value::String(text.into())
}

struct WireCounts {
    record_bytes: usize,
    summary_bytes: usize,
}

type PullResult = (Vec<Vec<Value>>, WireCounts);

impl WireCounts {
    fn total(&self) -> usize {
        self.record_bytes + self.summary_bytes
    }
}

struct BoltClient {
    stream: TcpStream,
}

impl BoltClient {
    fn connect(addr: std::net::SocketAddr) -> Result<Self, Box<dyn Error>> {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut hs = [0_u8; 20];
        hs[..4].copy_from_slice(&[0x60, 0x60, 0xb0, 0x17]);
        hs[6] = 4;
        hs[7] = 5;
        stream.write_all(&hs)?;
        let mut resp = [0_u8; 4];
        stream.read_exact(&mut resp)?;
        assert_eq!(resp, [0, 0, 4, 5]);
        let mut c = Self { stream };
        c.send(0x01, vec![map(&[("user_agent", s("bench/1"))])])?;
        let _ = c.recv_meta(0x70)?;
        c.send(0x6a, vec![map(&[("scheme", s("none"))])])?;
        let _ = c.recv_meta(0x70)?;
        Ok(c)
    }

    fn raw(&mut self, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
        for chunk in bytes.chunks(u16::MAX as usize) {
            self.stream.write_all(&(chunk.len() as u16).to_be_bytes())?;
            self.stream.write_all(chunk)?;
        }
        self.stream.write_all(&[0, 0])?;
        Ok(())
    }

    fn send(&mut self, tag: u8, fields: Vec<Value>) -> Result<(), Box<dyn Error>> {
        let payload = encode(&Value::Structure(tag, fields))?;
        self.raw(&payload)
    }

    fn recv_bytes(&mut self) -> Result<(Value, usize), Box<dyn Error>> {
        let mut bytes = Vec::new();
        loop {
            let mut header = [0_u8; 2];
            self.stream.read_exact(&mut header)?;
            let len = u16::from_be_bytes(header) as usize;
            if len == 0 {
                if bytes.is_empty() {
                    continue;
                }
                break;
            }
            let start = bytes.len();
            bytes.resize(start + len, 0);
            self.stream.read_exact(&mut bytes[start..])?;
        }
        let wire_bytes = bytes.len();
        Ok((decode(&bytes)?, wire_bytes))
    }

    fn recv_meta(
        &mut self,
        expected: u8,
    ) -> Result<(BTreeMap<String, Value>, usize), Box<dyn Error>> {
        let (val, wire) = self.recv_bytes()?;
        match val {
            Value::Structure(tag, mut fields) if tag == expected && fields.len() == 1 => {
                match fields.remove(0) {
                    Value::Map(m) => Ok((m, wire)),
                    other => Err(format!("expected map, got {other:?}").into()),
                }
            }
            Value::Structure(0x7f, fields) => Err(format!("bolt failure: {fields:?}").into()),
            other => Err(format!("unexpected bolt message: {other:?}").into()),
        }
    }

    fn run_and_pull(
        &mut self,
        db: &str,
        query: &str,
        params: Value,
        compact: bool,
    ) -> Result<PullResult, Box<dyn Error>> {
        let extra = if compact {
            map(&[
                ("db", s(db)),
                ("tx_metadata", map(&[("summary_details", s("compact"))])),
            ])
        } else {
            map(&[("db", s(db))])
        };
        self.send(0x10, vec![s(query), params, extra])?;
        let (_, run_wire) = self.recv_meta(0x70)?;
        self.send(
            0x3f,
            vec![map(&[
                ("n", Value::Integer(-1)),
                ("qid", Value::Integer(-1)),
            ])],
        )?;
        let mut record_bytes = 0;
        let mut summary_bytes = run_wire;
        let mut rows = Vec::new();
        loop {
            let (msg, wire) = self.recv_bytes()?;
            match msg {
                Value::Structure(0x71, mut fields) if fields.len() == 1 => {
                    record_bytes += wire;
                    if let Value::List(vals) = fields.remove(0) {
                        rows.push(vals);
                    }
                }
                Value::Structure(0x70, _) => {
                    summary_bytes += wire;
                    return Ok((
                        rows,
                        WireCounts {
                            record_bytes,
                            summary_bytes,
                        },
                    ));
                }
                Value::Structure(0x7f, fields) => {
                    return Err(format!("pull failure: {fields:?}").into());
                }
                other => return Err(format!("unexpected pull msg: {other:?}").into()),
            }
        }
    }
}

fn create_world(path: &Path) -> Result<(), Box<dyn Error>> {
    let schema = Schema::new()
        .node_type("Item")
        .node_type("Src")
        .attribute(AttrDef::new(
            "name",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new("bio", ValueType::Str, Kind::State, Cardinality::One).unindexed())
        .attribute(AttrDef::new(
            "ref_id",
            ValueType::Str,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p1",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p2",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p3",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p4",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p5",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p6",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p7",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p8",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p9",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ))
        .attribute(AttrDef::new(
            "p10",
            ValueType::I64,
            Kind::State,
            Cardinality::One,
        ));
    let mut w = World::create(path, schema)?;
    w.create_entity("Src", Some("src"))?;
    Ok(())
}

fn measure<F>(name: &str, mut f: F) -> Result<(), Box<dyn Error>>
where
    F: FnMut(usize) -> Result<WireCounts, Box<dyn Error>>,
{
    let mut times = Vec::with_capacity(21);
    let mut counts = WireCounts {
        record_bytes: 0,
        summary_bytes: 0,
    };
    for i in 0..22 {
        let now = Instant::now();
        let wire = f(i)?;
        if i > 0 {
            times.push(now.elapsed().as_micros());
        }
        counts = wire;
    }
    times.sort();
    println!(
        "{name},{},{},{},{},{}",
        times[10],
        times[19],
        counts.record_bytes,
        counts.summary_bytes,
        counts.total()
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    for name in [
        "single_node",
        "single_id",
        "single_id_compact",
        "batch_node",
        "batch_id",
        "batch_id_compact",
        "link_two",
        "link_one",
    ] {
        create_world(&dir.path().join(format!("{name}.kala")))?;
    }

    let config = ServerConfig {
        listen: vec!["127.0.0.1:0".parse()?],
        default_db: Some("single_node".into()),
        ..ServerConfig::default()
    };
    let server = Server::bind_accounts(dir.path(), config)?;
    let ListenAddr::Tcp(addr) = server.local_addrs()?[0] else {
        unreachable!()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let handle = thread::spawn(move || server.run(stop_flag));
    let mut client = BoltClient::connect(addr)?;

    let bio_1k = "x".repeat(1024);
    let bio_512 = "y".repeat(512);
    let batch_rows: Vec<Value> = (0..200)
        .map(|i| {
            map(&[
                ("name", s(&format!("item_{i}"))),
                ("p1", Value::Integer(i)),
                ("p2", Value::Integer(i + 1)),
                ("p3", Value::Integer(i + 2)),
                ("p4", Value::Integer(i + 3)),
                ("p5", Value::Integer(i + 4)),
                ("p6", Value::Integer(i + 5)),
                ("p7", Value::Integer(i + 6)),
                ("p8", Value::Integer(i + 7)),
                ("bio", s(&bio_512)),
            ])
        })
        .collect();
    let batch_params = map(&[("rows", Value::List(batch_rows))]);
    let single_params = map(&[("name", s("solo")), ("bio", s(&bio_1k))]);

    println!("case,median_us,p95_us,record_bytes,summary_bytes,total_bytes");
    measure("single_return_node", |_| {
        let (rows, wire) = client.run_and_pull(
            "single_node",
            "CREATE (n:Item {name: $name, p1: 1, p2: 2, p3: 3, p4: 4, p5: 5, p6: 6, p7: 7, p8: 8, p9: 9, p10: 10, bio: $bio}) RETURN n",
            single_params.clone(),
            false,
        )?;
        assert_eq!(rows.len(), 1);
        Ok(wire)
    })?;

    measure("single_return_element_id", |_| {
        let (rows, wire) = client.run_and_pull(
            "single_id",
            "CREATE (n:Item {name: $name, p1: 1, p2: 2, p3: 3, p4: 4, p5: 5, p6: 6, p7: 7, p8: 8, p9: 9, p10: 10, bio: $bio}) RETURN elementId(n)",
            single_params.clone(),
            false,
        )?;
        assert_eq!(rows.len(), 1);
        Ok(wire)
    })?;

    measure("single_return_element_id_compact", |_| {
        let (rows, wire) = client.run_and_pull(
            "single_id_compact",
            "CREATE (n:Item {name: $name, p1: 1, p2: 2, p3: 3, p4: 4, p5: 5, p6: 6, p7: 7, p8: 8, p9: 9, p10: 10, bio: $bio}) RETURN elementId(n)",
            single_params.clone(),
            true,
        )?;
        assert_eq!(rows.len(), 1);
        Ok(wire)
    })?;

    measure("batch200_return_node", |_| {
        let (rows, wire) = client.run_and_pull(
            "batch_node",
            "UNWIND $rows AS row CREATE (n:Item {name: row.name, p1: row.p1, p2: row.p2, p3: row.p3, p4: row.p4, p5: row.p5, p6: row.p6, p7: row.p7, p8: row.p8, bio: row.bio}) RETURN n",
            batch_params.clone(),
            false,
        )?;
        assert_eq!(rows.len(), 200);
        Ok(wire)
    })?;

    measure("batch200_return_element_id", |_| {
        let (rows, wire) = client.run_and_pull(
            "batch_id",
            "UNWIND $rows AS row CREATE (n:Item {name: row.name, p1: row.p1, p2: row.p2, p3: row.p3, p4: row.p4, p5: row.p5, p6: row.p6, p7: row.p7, p8: row.p8, bio: row.bio}) RETURN elementId(n)",
            batch_params.clone(),
            false,
        )?;
        assert_eq!(rows.len(), 200);
        Ok(wire)
    })?;

    measure("batch200_return_element_id_compact", |_| {
        let (rows, wire) = client.run_and_pull(
            "batch_id_compact",
            "UNWIND $rows AS row CREATE (n:Item {name: row.name, p1: row.p1, p2: row.p2, p3: row.p3, p4: row.p4, p5: row.p5, p6: row.p6, p7: row.p7, p8: row.p8, bio: row.bio}) RETURN elementId(n)",
            batch_params.clone(),
            true,
        )?;
        assert_eq!(rows.len(), 200);
        Ok(wire)
    })?;

    measure("two_roundtrip_link", |_| {
        let (r1, w1) = client.run_and_pull(
            "link_two",
            "MATCH (m {kala_handle: 'src'}) RETURN elementId(m)",
            map(&[]),
            false,
        )?;
        let id = match &r1[0][0] {
            Value::String(v) => v.clone(),
            other => panic!("expected elementId string, got {other:?}"),
        };
        let (r2, w2) = client.run_and_pull(
            "link_two",
            "CREATE (n:Item {ref_id: $id}) RETURN n",
            map(&[("id", s(&id))]),
            false,
        )?;
        assert_eq!(r2.len(), 1);
        Ok(WireCounts {
            record_bytes: w1.record_bytes + w2.record_bytes,
            summary_bytes: w1.summary_bytes + w2.summary_bytes,
        })
    })?;

    measure("one_roundtrip_link", |_| {
        let (rows, wire) = client.run_and_pull(
            "link_one",
            "MATCH (m {kala_handle: 'src'}) CREATE (n:Item {ref_id: elementId(m)}) RETURN elementId(n)",
            map(&[]),
            false,
        )?;
        assert_eq!(rows.len(), 1);
        Ok(wire)
    })?;

    drop(client);
    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(addr);
    handle.join().map_err(|_| "server thread panicked")??;
    Ok(())
}
