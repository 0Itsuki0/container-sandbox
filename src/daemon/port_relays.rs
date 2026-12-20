//! A running sandbox's published ports: the daemon listens on this Mac and relays each connection
//! to the container's IP, which the Mac reaches on the sandbox's `--internal` network (tested).
//! Not `container create --publish`: that is fixed at creation; these are read at each start.

use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::sandbox::PortMapping;
use crate::sandbox::container::container_ipv4;

const ACCEPT_POLL: Duration = Duration::from_millis(50);

/// Relaying one port; stops listening when dropped (connections already open run to their end).
pub(super) struct PortRelay {
    stop: Arc<AtomicBool>,
}

impl Drop for PortRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Relay `mapping` to container `container_id`, until the relay is dropped.
pub(super) fn start(mapping: PortMapping, container_id: &str) -> Result<PortRelay> {
    let listener = TcpListener::bind((mapping.host_ip, mapping.host_port))
        .with_context(|| format!("can't publish {mapping}"))?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (stopped, container_id) = (stop.clone(), container_id.to_owned());
    thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((client, _)) => {
                    let container_id = container_id.clone();
                    thread::spawn(move || {
                        if let Err(error) = relay(client, &container_id, mapping.container_port) {
                            eprintln!("port {mapping}: {error:#}");
                        }
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(ACCEPT_POLL),
                Err(_) => return,
            }
        }
    });
    Ok(PortRelay { stop })
}

/// Copy `client` to and from `container_port` in the container, both ways, until both ends close.
fn relay(client: TcpStream, container_id: &str, container_port: u16) -> Result<()> {
    // Accepted from a non-blocking listener: macOS hands it over non-blocking too.
    client.set_nonblocking(false)?;
    // Looked up per connection: it can change between starts.
    let container = TcpStream::connect((container_ipv4(container_id)?, container_port))?;
    let (mut from_client, mut to_container) = (client.try_clone()?, container.try_clone()?);
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_container);
        let _ = to_container.shutdown(Shutdown::Write);
    });
    let (mut from_container, mut to_client) = (container, client);
    let _ = io::copy(&mut from_container, &mut to_client);
    let _ = to_client.shutdown(Shutdown::Write);
    let _ = upload.join();
    Ok(())
}
