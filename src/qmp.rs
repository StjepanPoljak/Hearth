use anyhow::{ Context, Result };
use crate::{ BpfHandle, Job, JobResult };
use serde_json::{ json, Value };
use std::io::{ BufWriter, Write };
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{ UnixListener, UnixStream };

/* A monitor that speaks QMP, QEMU's machine protocol, so that its clients
 * (qmp-shell, socat, a few lines of Python) work with it: JSON objects,
 * a greeting, capabilities negotiation, then {"execute": ...} commands,
 * each answered with {"return": ...} or {"error": ...}. The commands are
 * Hearth's own, for now the BPF programs in the guest:
 *
 *   bpf-load {"path": OBJECT, "attach": BOOL}  -> [{"id", "section", "attached"}]
 *   bpf-attach {"id": ID}, bpf-detach {"id": ID}, bpf-unload {"id": ID}
 *   bpf-list                                   -> [{"id", "object", "section", "attached"}]
 *
 * One client at a time. */
pub fn serve(path: &str, bpf: BpfHandle) -> Result<()> {
    /* Replace a socket left behind by an earlier run, nothing else. */
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("--qmp unix:{}", path))?;
    println!("QMP monitor on unix:{}\r", path);
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            if let Err(e) = session(client, &bpf) {
                println!("QMP client: {}\r", e);
            }
        }
    });
    Ok(())
}

fn send(out: &mut impl Write, msg: Value) -> std::io::Result<()> {
    out.write_all(msg.to_string().as_bytes())?;
    out.write_all(b"\r\n")?;
    out.flush()
}

fn error(class: &str, desc: impl Into<String>) -> Value {
    json!({ "error": { "class": class, "desc": desc.into() } })
}

fn session(client: UnixStream, bpf: &BpfHandle) -> Result<()> {
    let mut out = BufWriter::new(client.try_clone()?);
    send(&mut out, json!({ "QMP": {
        "version": { "qemu": { "major": 0, "minor": 0, "micro": 0 }, "package": "Hearth" },
        "capabilities": []
    }}))?;
    let mut negotiated = false;
    for msg in serde_json::Deserializer::from_reader(client).into_iter::<Value>() {
        let msg = match msg {
            Ok(msg) => msg,
            Err(e) if e.is_eof() || e.is_io() => break,
            Err(e) => {
                send(&mut out, error("GenericError", format!("JSON parse error: {}", e)))?;
                break;
            }
        };
        let mut reply = match msg.get("execute").and_then(Value::as_str) {
            None => error("GenericError", "QMP input must be an object with \"execute\""),
            Some("qmp_capabilities") => {
                negotiated = true;
                json!({ "return": {} })
            }
            Some(_) if !negotiated =>
                error("CommandNotFound", "Expecting capabilities negotiation with 'qmp_capabilities'"),
            Some(command) => execute(command, msg.get("arguments").unwrap_or(&json!({})), bpf)
        };
        if let Some(id) = msg.get("id") {
            reply["id"] = id.clone();
        }
        send(&mut out, reply)?;
    }
    Ok(())
}

fn execute(command: &str, args: &Value, bpf: &BpfHandle) -> Value {
    let id = || args.get("id").and_then(Value::as_u64).map(|id| id as u32)
        .ok_or("parameter 'id' is missing, or not a number".to_string());
    let result: JobResult = match command {
        "bpf-load" => match args.get("path").and_then(Value::as_str) {
            Some(path) => bpf.load(path, args.get("attach").and_then(Value::as_bool).unwrap_or(false)),
            None => Err("parameter 'path' is missing".into())
        },
        "bpf-attach" => id().and_then(|id| bpf.run(Job::Attach(id))),
        "bpf-detach" => id().and_then(|id| bpf.run(Job::Detach(id))),
        "bpf-unload" => id().and_then(|id| bpf.run(Job::Unload(id))),
        "bpf-list" => Ok(bpf.list()),
        _ => return error("CommandNotFound", format!("The command {} has not been found", command))
    };
    match result {
        Ok(value) => json!({ "return": value }),
        Err(e) => error("GenericError", e)
    }
}
