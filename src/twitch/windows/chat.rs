//! Gemelo del despertador del chat fuera de Unix, sólo con std: sin `poll`
//! no se puede esperar a la vez al socket y al despertador, así que se espera
//! al socket a tramos de `POLL` y entre uno y otro se mira el despertador.

use super::{POLL, Waker};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Mismo nombre que el par de sockets de Unix al que sustituye: los dos
/// extremos comparten una bandera. Escribir la levanta; leer la baja y
/// devuelve un byte, o `WouldBlock` si no estaba levantada (nunca bloquea).
pub(super) struct UnixStream(Arc<AtomicBool>);

impl UnixStream {
    pub(super) fn pair() -> std::io::Result<(Self, Self)> {
        let flag = Arc::new(AtomicBool::new(false));
        Ok((Self(flag.clone()), Self(flag)))
    }

    /// Ya es no bloqueante.
    pub(super) fn set_nonblocking(&self, _nonblocking: bool) -> std::io::Result<()> {
        Ok(())
    }
}

impl Write for &UnixStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !buf.is_empty() {
            self.0.store(true, Ordering::Release);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Read for &UnixStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || !self.0.swap(false, Ordering::AcqRel) {
            return Err(ErrorKind::WouldBlock.into());
        }
        buf[0] = 1;
        Ok(1)
    }
}

/// Espera a que `sock` tenga datos (o se cierre), a que se despierte el hilo o
/// a que pase `timeout`. `true` sólo si hay algo que leer del socket. Un
/// despertar llega como mucho un `POLL` tarde.
pub(super) fn socket_ready(sock: &TcpStream, wake: &UnixStream, waker: &Waker, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    // El plazo de lectura es del socket: se toma prestado y se devuelve.
    let previous = sock.read_timeout().ok().flatten();
    let ready = loop {
        let woken = wake.0.load(Ordering::Acquire);
        if woken {
            waker.drain();
        }
        // Despierto, sólo se mira si ya hay datos.
        let left = deadline.saturating_duration_since(Instant::now());
        let wait = if woken { Duration::from_millis(1) } else { left.min(POLL) };
        if !wait.is_zero() {
            if sock.set_read_timeout(Some(wait)).is_err() {
                // Sin plazo no se puede esperar: que lo resuelva la lectura.
                break true;
            }
            match sock.peek(&mut [0u8]) {
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                // Datos, cierre o error: lo cuenta la lectura.
                _ => break true,
            }
        }
        if woken || Instant::now() >= deadline {
            break false;
        }
    };
    let _ = sock.set_read_timeout(previous);
    ready
}

#[cfg(test)]
mod tests {
    use super::super::ChatHandle;
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn idle_connection_sleeps_until_data_or_wake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let (wake_tx, wake_rx) = UnixStream::pair().unwrap();
        let (outgoing, _rx) = crossbeam_channel::bounded(2);
        let handle = ChatHandle { outgoing, stop: Arc::default(), waker: Some(wake_tx) };
        let waker = Waker(Some(wake_rx));
        let wake = waker.0.as_ref().unwrap();

        // Sin nada: agota el plazo.
        let start = Instant::now();
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_millis(60)));
        assert!(start.elapsed() >= Duration::from_millis(50));

        // Un envío (o soltar el handle) despierta y se vacía el despertador.
        assert!(handle.send("hola".into()));
        assert!(handle.send("adiós".into()));
        assert!(!handle.send("lleno".into()));
        let start = Instant::now();
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_millis(10)), "el despertador quedó sin vaciar");

        // Despierta también a mitad de una espera larga.
        let late = std::thread::spawn({
            let flag = handle.waker.as_ref().unwrap().0.clone();
            move || {
                std::thread::sleep(Duration::from_millis(100));
                flag.store(true, Ordering::Release);
            }
        });
        let start = Instant::now();
        assert!(!socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(1));
        late.join().unwrap();

        // Datos del servidor; el plazo de lectura del socket queda como estaba.
        sock.set_read_timeout(Some(POLL)).unwrap();
        server.write_all(b"PING :tmi.twitch.tv\r\n").unwrap();
        assert!(socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
        assert_eq!(sock.read_timeout().unwrap(), Some(POLL));
        drop(handle);
        assert!(socket_ready(&sock, wake, &waker, Duration::from_secs(5)));
        assert!(!wake.0.load(Ordering::Acquire), "se vacía aunque haya datos");
    }
}
