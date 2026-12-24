#!/usr/bin/env python3
"""A small S3-compatible object store for the remote-paging ITs (run.sh it19a / it19b), stdlib only.

  objstore.py --listen ADDR:PORT --root DIR [--access-key ID --secret-file FILE]

Path-style buckets (`/<bucket>/<key>`, objects as files under DIR/<bucket>/), HTTP/1.1 keep-alive:
PUT (Content-Length; the body must match `x-amz-content-sha256`, else 400
XAmzContentSHA256Mismatch), GET (whole, or one `Range: bytes=a-b` → 206 / 416), HEAD, DELETE
(204, missing keys too) and ListObjectsV2 (`?list-type=2&prefix=…&max-keys=…&continuation-token=…`).
With an access key every request must carry a valid AWS Signature V4 (service `s3`; the canonical
request is rebuilt from what arrived), else 403 SignatureDoesNotMatch.

Faults and observation, unsigned, under `/__ctl/` (never a bucket name):

  POST /__ctl/set?outage=reset|503|off    every S3 request: connection reset (RST), 503, or served
  POST /__ctl/set?corrupt=SUBSTR[&after=N][&limit=M]
                                          flip the first byte of Range GET answers for keys
                                          containing SUBSTR, skipping the first N such answers and
                                          corrupting at most M (default: all); `corrupt=` stops it
  POST /__ctl/set?missing=SUBSTR[,SUBSTR…]  404 for keys containing any of them (`missing=` stops it)
  POST /__ctl/set?delay=MS                every S3 request answered that much later, however many there
                                          are at once (a store that is far away); `delay=0` stops it
  POST /__ctl/reset                       all of the above off, the log and counters cleared
  GET  /__ctl/state                       the faults and counters (requests per method, bytes sent)
  GET  /__ctl/log                         every S3 request as a JSON array (method, key, range,
                                          status, bytes, corrupted, t)
  GET  /__ctl/ls?prefix=BUCKET/PREFIX     objects under it: [{"key", "size"}] (key with its bucket)

It prints `serving ADDR:PORT` once listening.
"""

import argparse
import base64
import hashlib
import hmac
import json
import os
import socket
import struct
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

EMPTY_SHA256 = hashlib.sha256(b"").hexdigest()
CHUNK = 1 << 20

LOCK = threading.Lock()
FAULTS = {"outage": "off", "corrupt": "", "after": 0, "limit": -1, "missing": [], "delay": 0}
STATE = {"seen": 0, "corrupted": 0, "requests": {}, "bytes_sent": 0, "log": []}


def reset_state():
    FAULTS.update(outage="off", corrupt="", after=0, limit=-1, missing=[], delay=0)
    STATE.update(seen=0, corrupted=0, requests={}, bytes_sent=0, log=[])


def s3_quote(s, keep_slash):
    return urllib.parse.quote(s, safe="/-_.~" if keep_slash else "-_.~")


def xml_escape(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace('"', "&quot;")


def hmac256(key, msg):
    return hmac.new(key, msg.encode(), hashlib.sha256).digest()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "propel-it-objstore"

    def log_message(self, fmt, *args):
        pass

    # ---- plumbing ----------------------------------------------------------------------------

    def send(self, status, body=b"", ctype="application/xml", headers=None, length=None):
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body) if length is None else length))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        if body and self.command != "HEAD":
            self.wfile.write(body)

    def error(self, status, code, message, key=""):
        body = ("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>%s</Code><Message>%s</Message>"
                "<Key>%s</Key></Error>" % (code, xml_escape(message), xml_escape(key))).encode()
        self.send(status, body)
        return status

    def record(self, key, rng, status, sent, corrupted):
        with LOCK:
            r = STATE["requests"]
            r[self.command] = r.get(self.command, 0) + 1
            STATE["bytes_sent"] += sent
            STATE["log"].append({"method": self.command, "key": key, "range": rng, "status": status,
                                 "bytes": sent, "corrupted": corrupted, "t": time.time()})

    def drain_body(self):
        n = int(self.headers.get("Content-Length") or 0)
        while n > 0:
            got = self.rfile.read(min(n, CHUNK))
            if not got:
                break
            n -= len(got)

    # ---- dispatch ----------------------------------------------------------------------------

    def handle_any(self):
        url = urllib.parse.urlsplit(self.path)
        if url.path.startswith("/__ctl/"):
            self.drain_body()
            return self.control(url.path[len("/__ctl/"):], urllib.parse.parse_qs(url.query, keep_blank_values=True))
        with LOCK:
            outage, delay = FAULTS["outage"], FAULTS["delay"]
        if delay:
            time.sleep(delay / 1000)
        if outage == "reset":
            # RST, not FIN: the client sees a transport error mid-request.
            self.connection.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            self.close_connection = True
            self.record("", None, 0, 0, False)
            self.connection.close()
            return
        if outage == "503":
            self.drain_body()
            self.record("", None, 503, 0, False)
            return self.error(503, "ServiceUnavailable", "outage (IT fault)")
        if self.server.secret is not None and not self.signature_ok(url):
            self.drain_body()
            self.record("", None, 403, 0, False)
            return self.error(403, "SignatureDoesNotMatch", "the request signature does not match")
        parts = urllib.parse.unquote(url.path).lstrip("/").split("/", 1)
        bucket, key = parts[0], (parts[1] if len(parts) > 1 else "")
        if not bucket or bucket.startswith("__") or ".." in key.split("/") or "\0" in key:
            self.drain_body()
            return self.error(400, "InvalidRequest", "bad bucket or key", key)
        query = urllib.parse.parse_qs(url.query, keep_blank_values=True)
        if self.command == "GET" and not key:
            return self.list_objects(bucket, query)
        with LOCK:
            missing = any(s and s in key for s in FAULTS["missing"])
        if missing and self.command in ("GET", "HEAD"):
            self.record(key, None, 404, 0, False)
            return self.error(404, "NoSuchKey", "The specified key does not exist.", key)
        handler = {"PUT": self.put, "GET": self.get, "HEAD": self.get, "DELETE": self.delete}.get(self.command)
        if handler is None:
            self.drain_body()
            return self.error(405, "MethodNotAllowed", self.command, key)
        return handler(bucket, key)

    do_GET = do_PUT = do_HEAD = do_DELETE = do_POST = handle_any

    # ---- SigV4 -------------------------------------------------------------------------------

    def signature_ok(self, url):
        auth = self.headers.get("Authorization", "")
        if not auth.startswith("AWS4-HMAC-SHA256 "):
            return False
        fields = dict(p.strip().split("=", 1) for p in auth[len("AWS4-HMAC-SHA256 "):].split(",") if "=" in p)
        try:
            key_id, date, region, service, _ = fields["Credential"].split("/")
            signed = fields["SignedHeaders"].split(";")
            sig = fields["Signature"]
        except (KeyError, ValueError):
            return False
        if key_id != self.server.access_key:
            return False
        amz_date = self.headers.get("x-amz-date", "")
        payload = self.headers.get("x-amz-content-sha256", "")
        pairs = urllib.parse.parse_qsl(url.query, keep_blank_values=True)
        query = "&".join("%s=%s" % kv for kv in sorted((s3_quote(k, False), s3_quote(v, False)) for k, v in pairs))
        headers = "".join("%s:%s\n" % (h, " ".join((self.headers.get(h) or "").split())) for h in signed)
        canonical = "\n".join([self.command, url.path or "/", query, headers, ";".join(signed), payload])
        scope = "/".join([date, region, service, "aws4_request"])
        to_sign = "\n".join(["AWS4-HMAC-SHA256", amz_date, scope, hashlib.sha256(canonical.encode()).hexdigest()])
        k = hmac256(("AWS4" + self.server.secret).encode(), date)
        for part in (region, service, "aws4_request"):
            k = hmac256(k, part)
        want = hmac.new(k, to_sign.encode(), hashlib.sha256).hexdigest()
        return hmac.compare_digest(want, sig)

    # ---- objects -----------------------------------------------------------------------------

    def file(self, bucket, key):
        return os.path.join(self.server.root, bucket, *key.split("/"))

    def put(self, bucket, key):
        n = self.headers.get("Content-Length")
        if n is None:
            return self.error(411, "MissingContentLength", "PUT needs Content-Length", key)
        n = int(n)
        want = self.headers.get("x-amz-content-sha256", "UNSIGNED-PAYLOAD")
        path = self.file(bucket, key)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        tmp = "%s.tmp-%d" % (path, threading.get_ident())
        h = hashlib.sha256()
        with open(tmp, "wb") as f:
            left = n
            while left > 0:
                got = self.rfile.read(min(left, CHUNK))
                if not got:
                    break
                h.update(got)
                f.write(got)
                left -= len(got)
        if left > 0 or (want != "UNSIGNED-PAYLOAD" and h.hexdigest() != want):
            os.unlink(tmp)
            self.record(key, None, 400, 0, False)
            return self.error(400, "XAmzContentSHA256Mismatch", "the body is not what x-amz-content-sha256 says", key)
        os.replace(tmp, path)
        self.record(key, None, 200, 0, False)
        return self.send(200, headers={"ETag": '"%s"' % h.hexdigest()[:32]})

    def get(self, bucket, key):
        path = self.file(bucket, key)
        try:
            f = open(path, "rb")
        except (FileNotFoundError, IsADirectoryError, NotADirectoryError):
            self.record(key, None, 404, 0, False)
            return self.error(404, "NoSuchKey", "The specified key does not exist.", key)
        with f:
            size = os.fstat(f.fileno()).st_size
            rng = self.headers.get("Range")
            off, n, status, extra = 0, size, 200, {"Accept-Ranges": "bytes"}
            if rng:
                try:
                    unit, spec = rng.split("=", 1)
                    a, b = spec.split("-", 1)
                    if unit.strip() != "bytes" or "," in spec or not a:
                        raise ValueError
                    off = int(a)
                    end = min(int(b), size - 1) if b else size - 1
                except ValueError:
                    self.record(key, rng, 400, 0, False)
                    return self.error(400, "InvalidArgument", "unsupported Range %r" % rng, key)
                if off >= size or end < off:
                    self.record(key, rng, 416, 0, False)
                    return self.error(416, "InvalidRange", "The requested range is not satisfiable", key)
                n, status = end - off + 1, 206
                extra["Content-Range"] = "bytes %d-%d/%d" % (off, end, size)
            corrupt = False
            if rng and self.command == "GET":
                with LOCK:
                    c = FAULTS["corrupt"]
                    if c and c in key:
                        STATE["seen"] += 1
                        if STATE["seen"] > FAULTS["after"] and (FAULTS["limit"] < 0 or STATE["corrupted"] < FAULTS["limit"]):
                            STATE["corrupted"] += 1
                            corrupt = True
            mtime = os.fstat(f.fileno()).st_mtime
            extra["ETag"] = '"%x-%x"' % (size, int(mtime * 1e6))
            self.send(status, ctype="application/octet-stream", headers=extra, length=n)
            if self.command == "HEAD":
                self.record(key, rng, status, 0, False)
                return status
            if corrupt:
                f.seek(off)
                body = bytearray(f.read(n))
                body[0] ^= 0xFF
                self.wfile.write(body)
            else:
                sent = 0
                while sent < n:
                    k = os.sendfile(self.connection.fileno(), f.fileno(), off + sent, min(n - sent, 8 * CHUNK))
                    if k == 0:
                        break
                    sent += k
            self.record(key, rng, status, n, corrupt)
            return status

    def delete(self, bucket, key):
        self.drain_body()
        try:
            os.unlink(self.file(bucket, key))
        except (FileNotFoundError, IsADirectoryError):
            pass
        self.record(key, None, 204, 0, False)
        return self.send(204, ctype="text/plain", length=0)

    def keys(self, bucket, prefix):
        top = os.path.join(self.server.root, bucket)
        out = []
        for d, _, files in os.walk(top):
            for name in files:
                if ".tmp-" in name:
                    continue
                full = os.path.join(d, name)
                key = os.path.relpath(full, top).replace(os.sep, "/")
                if key.startswith(prefix):
                    st = os.stat(full)
                    out.append((key, st.st_size, st.st_mtime))
        out.sort()
        return out

    def list_objects(self, bucket, q):
        one = lambda k, d="": (q.get(k) or [d])[0]
        if one("list-type") != "2":
            return self.error(400, "InvalidArgument", "only ListObjectsV2 (list-type=2)")
        prefix, token = one("prefix"), one("continuation-token")
        max_keys = max(1, min(int(one("max-keys", "1000")), 1000))
        after = base64.urlsafe_b64decode(token.encode()).decode() if token else one("start-after")
        keys = [k for k in self.keys(bucket, prefix) if k[0] > after]
        page, more = keys[:max_keys], len(keys) > max_keys
        body = ["<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
                "<Name>%s</Name><Prefix>%s</Prefix><KeyCount>%d</KeyCount><MaxKeys>%d</MaxKeys><IsTruncated>%s</IsTruncated>"
                % (xml_escape(bucket), xml_escape(prefix), len(page), max_keys, "true" if more else "false")]
        if token:
            body.append("<ContinuationToken>%s</ContinuationToken>" % xml_escape(token))
        if more:
            body.append("<NextContinuationToken>%s</NextContinuationToken>"
                        % base64.urlsafe_b64encode(page[-1][0].encode()).decode())
        for key, size, mtime in page:
            stamp = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(mtime))
            body.append("<Contents><Key>%s</Key><LastModified>%s</LastModified><ETag>&quot;%x-%x&quot;</ETag>"
                        "<Size>%d</Size><StorageClass>STANDARD</StorageClass></Contents>"
                        % (xml_escape(key), stamp, size, int(mtime * 1e6), size))
        body.append("</ListBucketResult>")
        self.record(prefix, None, 200, 0, False)
        return self.send(200, "".join(body).encode())

    # ---- control -----------------------------------------------------------------------------

    def control(self, op, q):
        one = lambda k, d="": (q.get(k) or [d])[0]
        with LOCK:
            if op == "set":
                if "outage" in q:
                    if one("outage") not in ("off", "reset", "503"):
                        return self.send(400, b'{"error": "outage is off, reset or 503"}', "application/json")
                    FAULTS["outage"] = one("outage")
                if "corrupt" in q:
                    FAULTS.update(corrupt=one("corrupt"), after=int(one("after", "0")), limit=int(one("limit", "-1")))
                    STATE.update(seen=0, corrupted=0)
                if "missing" in q:
                    FAULTS["missing"] = [s for s in one("missing").split(",") if s]
                if "delay" in q:
                    FAULTS["delay"] = int(one("delay", "0"))
                body = FAULTS
            elif op == "reset":
                reset_state()
                body = FAULTS
            elif op == "state":
                body = dict(FAULTS, **{k: v for k, v in STATE.items() if k != "log"})
            elif op == "log":
                body = STATE["log"]
            elif op == "ls":
                prefix = one("prefix")
                bucket, _, rest = prefix.partition("/")
                body = None
            else:
                return self.send(404, b'{"error": "no such control"}', "application/json")
            data = json.dumps(body).encode() if body is not None else None
        if data is None:
            data = json.dumps([{"key": "%s/%s" % (bucket, k), "size": s} for k, s, _ in self.keys(bucket, rest)]).encode()
        return self.send(200, data, "application/json")


class Server(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 128

    def handle_error(self, request, client_address):
        # A connection reset on purpose (outage=reset) or by the client is no news.
        e = sys.exc_info()[1]
        if not isinstance(e, (OSError, ValueError)):
            super().handle_error(request, client_address)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--listen", required=True, help="ADDR:PORT")
    ap.add_argument("--root", required=True)
    ap.add_argument("--access-key")
    ap.add_argument("--secret-file", help="the secret access key, alone in a file")
    a = ap.parse_args()
    if bool(a.access_key) != bool(a.secret_file):
        ap.error("--access-key and --secret-file go together")
    host, _, port = a.listen.rpartition(":")
    os.makedirs(a.root, exist_ok=True)
    srv = Server((host, int(port)), Handler)
    srv.root = os.path.abspath(a.root)
    srv.access_key = a.access_key
    srv.secret = open(a.secret_file).read().strip() if a.secret_file else None
    print("serving %s (%s)" % (a.listen, "SigV4" if srv.secret else "unsigned"), flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
