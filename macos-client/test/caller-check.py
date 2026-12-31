#!/usr/bin/env python3
"""caller-check.py - loopback caller check of ofs-mac-nfs.

Starts the daemon on a local export and sends RPC NULL calls with
AUTH_SYS credentials for the current uid, root, and another uid.
Also checks allow_uid and caller_check = no.

usage: caller-check.py <ofs-mac-nfs binary>
"""
import os, socket, struct, subprocess, sys, tempfile, time

BIN = sys.argv[1]
PASS = FAIL = 0

def ok(m):
    global PASS
    PASS += 1
    print("PASS", m)

def bad(m):
    global FAIL
    FAIL += 1
    print("FAIL", m)

def xdr_opaque(b):
    return struct.pack(">I", len(b)) + b + b"\0" * ((4 - len(b) % 4) % 4)

def call(port, flavor, uid=0):
    xid = 0x12345678
    body = struct.pack(">IIIII", xid, 0, 2, 100000, 2)  # CALL, rpcvers 2, portmap? use NFS
    # program NFS 100003 version 3 proc 0 NULL
    body = struct.pack(">IIIIII", xid, 0, 2, 100003, 3, 0)
    if flavor == "unix":
        cred = struct.pack(">I", 0) + xdr_opaque(b"test") + struct.pack(">III", uid, uid, 0)
        body += struct.pack(">I", 1) + xdr_opaque(cred)
    else:
        body += struct.pack(">II", 0, 0)
    body += struct.pack(">II", 0, 0)  # verifier AUTH_NULL
    frag = struct.pack(">I", 0x80000000 | len(body)) + body
    s = socket.create_connection(("127.0.0.1", port), timeout=5)
    try:
        s.sendall(frag)
    except OSError:
        s.close()
        return "closed"
    hdr = b""
    while len(hdr) < 4:
        try:
            c = s.recv(4 - len(hdr))
        except OSError:
            s.close()
            return "closed"
        if not c:
            s.close()
            return "closed"
        hdr += c
    n = struct.unpack(">I", hdr)[0] & 0x7FFFFFFF
    data = b""
    while len(data) < n:
        c = s.recv(n - len(data))
        if not c:
            break
        data += c
    s.close()
    # reply: xid, msg_type=1, reply_stat
    if len(data) < 12:
        return "short"
    _, mtype, stat = struct.unpack(">III", data[:12])
    if mtype != 1:
        return "not-reply"
    if stat == 0:
        return "accepted"
    return "denied"

def start(extra):
    d = tempfile.mkdtemp(prefix="ofs-caller-")
    os.makedirs(os.path.join(d, "export"))
    conf = os.path.join(d, "conf")
    with open(conf, "w") as f:
        f.write("listen = 127.0.0.1:0\n")
        f.write(extra)
        f.write("[export local]\nbackend = local\npath = %s\n" % os.path.join(d, "export"))
    log = open(os.path.join(d, "log"), "w+")
    p = subprocess.Popen([BIN, "--config", conf], stdout=subprocess.PIPE, stderr=log, text=True)
    port = None
    deadline = time.time() + 10
    while time.time() < deadline:
        line = p.stdout.readline()
        if line.startswith("LISTENING"):
            port = int(line.split(":")[-1])
            break
        if p.poll() is not None:
            break
    return p, port, log

def stop(p):
    p.terminate()
    try:
        p.wait(5)
    except Exception:
        p.kill()

me = os.getuid()
other = me + 1 if me != 0 else 1

p, port, log = start("")
if port is None:
    bad("daemon started with default caller check")
    log.seek(0); print(log.read())
else:
    ok("daemon started with default caller check")
    r = call(port, "unix", me)
    (ok if r == "accepted" else bad)("AUTH_SYS uid %d (daemon user) is accepted: %s" % (me, r))
    r = call(port, "unix", 0)
    if me == 0:
        (ok if r == "accepted" else bad)("AUTH_SYS root is accepted: %s" % r)
    else:
        if me == 0:
            (ok if r == "accepted" else bad)("AUTH_SYS uid 0 (root) is accepted: %s" % r)
        else:
            (ok if r == "denied" else bad)("forged AUTH_SYS uid 0 from non-root is denied: %s" % r)
    r = call(port, "unix", other)
    (ok if r == "denied" else bad)("AUTH_SYS uid %d (another user) is denied: %s" % (other, r))
    r = call(port, "null")
    (ok if r == "accepted" else bad)("AUTH_NULL from the daemon user is accepted: %s" % r)
stop(p)

# allow_uid names a different user: the daemon user is then refused at connect,
# unless the daemon user is root.
p, port, log = start("allow_uid = %d\n" % other)
if port is None:
    bad("daemon started with allow_uid")
else:
    r = call(port, "unix", other)
    if me == 0:
        (ok if r == "accepted" else bad)("root connection allowed when allow_uid is another user: %s" % r)
    else:
        (ok if r == "closed" else bad)("connection from uid %d refused when allow_uid = %d: %s" % (me, other, r))
stop(p)

p, port, log = start("caller_check = no\n")
if port is None:
    bad("daemon started with caller_check = no")
else:
    r = call(port, "unix", other)
    (ok if r == "accepted" else bad)("caller_check = no accepts AUTH_SYS uid %d: %s" % (other, r))
stop(p)

print("TOTAL PASS", PASS)
print("TOTAL FAIL", FAIL)
sys.exit(0 if FAIL == 0 else 1)
