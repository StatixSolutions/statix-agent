//! Local LXC terminal sessions. All PTY operations run on blocking threads.
use super::{
    execution,
    protocol::{
        ConsoleCloseBody, ConsoleDataOutBody, ConsoleErrorBody, ConsoleOpenBody, ConsoleOpenedBody,
    },
    session::OutboundMessage,
};
use crate::jobs::runners::container::lxc::runtime_command;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    sync::mpsc as std_mpsc,
    time::Duration,
};
use tokio::sync::mpsc;

pub(super) enum Command {
    Data(String),
    Resize(u16, u16),
    Close,
}

fn error(
    tx: &mpsc::UnboundedSender<OutboundMessage>,
    id: &str,
    code: &str,
    message: impl ToString,
) {
    let _ = tx.send(OutboundMessage::ConsoleError(ConsoleErrorBody {
        session_id: id.into(),
        code: code.into(),
        message: message.to_string(),
    }));
}

pub(super) async fn run(
    open: ConsoleOpenBody,
    tx: mpsc::UnboundedSender<OutboundMessage>,
    rx: std_mpsc::Receiver<Command>,
    monitor_command: std_mpsc::Sender<Command>,
) {
    let name = execution::runtime_name(&open.runtime_id);
    match execution::lxc_state(&name).await {
        Ok(Some(state)) if state == "RUNNING" => {}
        Ok(_) => {
            error(
                &tx,
                &open.session_id,
                "runtime_not_running",
                "runtime is not running",
            );
            return;
        }
        Err(e) => {
            error(&tx, &open.session_id, "pty_start_failed", e);
            return;
        }
    }
    let runtime_id = open.runtime_id.clone();
    let handle = tokio::task::spawn_blocking(move || run_blocking(open, tx, rx));
    // Container shutdown can leave helper processes waiting; check independently of PTY activity.
    tokio::pin!(handle);
    loop {
        tokio::select! {
            _ = &mut handle => break,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                if !matches!(execution::lxc_state(&execution::runtime_name(&runtime_id)).await, Ok(Some(state)) if state == "RUNNING") {
                    let _ = monitor_command.send(Command::Close);
                }
            }
        }
    }
}

fn run_blocking(
    open: ConsoleOpenBody,
    tx: mpsc::UnboundedSender<OutboundMessage>,
    rx: std_mpsc::Receiver<Command>,
) {
    let id = &open.session_id;
    let result = (|| -> anyhow::Result<_> {
        let pair = native_pty_system().openpty(PtySize {
            rows: open.rows,
            cols: open.cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let args = runtime_command(
            "lxc-attach",
            &execution::runtime_name(&open.runtime_id),
            &[
                "--".into(),
                "su".into(),
                "--pty".into(),
                "-l".into(),
                "statix".into(),
                "-c".into(),
                "export TERM=xterm-256color; exec /bin/bash -l".into(),
            ],
        );
        let mut command = CommandBuilder::new(&args[0]);
        command.args(&args[1..]);
        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        Ok((pair.master, reader, writer, child))
    })();
    let (master, mut reader, mut writer, mut child) = match result {
        Ok(v) => v,
        Err(e) => {
            error(&tx, id, "pty_start_failed", e);
            return;
        }
    };
    let _ = tx.send(OutboundMessage::ConsoleOpened(ConsoleOpenedBody {
        session_id: id.clone(),
        runtime_id: open.runtime_id,
    }));
    let (write_tx, write_rx) = std_mpsc::channel::<String>();
    let (write_error_tx, write_error_rx) = std_mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(data) = write_rx.recv() {
            if let Err(e) = writer.write_all(data.as_bytes()) {
                let _ = write_error_tx.send(e);
                break;
            }
        }
    });
    let (read_tx, read_rx) = std_mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let mut bytes = [0; 8192];
        let mut pending = Vec::new();
        loop {
            match reader.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    pending.extend_from_slice(&bytes[..n]);
                    loop {
                        match std::str::from_utf8(&pending) {
                            Ok(s) => {
                                if !s.is_empty() {
                                    let _ = read_tx.send(s.to_owned());
                                }
                                pending.clear();
                                break;
                            }
                            Err(e) => {
                                let valid = e.valid_up_to();
                                if valid > 0 {
                                    let _ = read_tx.send(
                                        String::from_utf8_lossy(&pending[..valid]).into_owned(),
                                    );
                                    pending.drain(..valid);
                                }
                                if let Some(len) = e.error_len() {
                                    let _ = read_tx.send("�".into());
                                    pending.drain(..len);
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        if !pending.is_empty() {
            let _ = read_tx.send(String::from_utf8_lossy(&pending).into_owned());
        }
    });
    loop {
        while let Ok(data) = read_rx.try_recv() {
            let _ = tx.send(OutboundMessage::ConsoleData(ConsoleDataOutBody {
                session_id: id.clone(),
                data,
            }));
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Command::Data(data)) => {
                if write_tx.send(data).is_err() {
                    break;
                }
            }
            Ok(Command::Resize(cols, rows)) => {
                if let Err(e) = master.resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                }) {
                    error(&tx, id, "pty_io_failed", e);
                    break;
                }
            }
            Ok(Command::Close) | Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
        }
        if let Ok(e) = write_error_rx.try_recv() {
            error(&tx, id, "pty_io_failed", e);
            break;
        }
        if !matches!(child.try_wait(), Ok(None)) || reader_thread.is_finished() {
            break;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    drop(write_tx);
    drop(master);
    while let Ok(data) = read_rx.try_recv() {
        let _ = tx.send(OutboundMessage::ConsoleData(ConsoleDataOutBody {
            session_id: id.clone(),
            data,
        }));
    }
    let _ = tx.send(OutboundMessage::ConsoleClose(ConsoleCloseBody {
        session_id: id.clone(),
        reason: Some("terminal session closed".into()),
    }));
}
