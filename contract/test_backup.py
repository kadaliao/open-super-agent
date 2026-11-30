"""备份：导出 → 上传 → 确认 → 服务自己重启后换上备份里的数据。
备份文件的格式不能变（以前导出的还要能恢复），所以这里按格式另写一份解密，不用服务自己的。"""
import base64
import io
import json
import struct
import time
import zipfile

import httpx
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.scrypt import Scrypt

from conftest import until

PASS = "correct horse battery"


def b64(s: str) -> str:
    return base64.b64encode(s.encode()).decode()


def decrypt(data: bytes, passphrase: str) -> bytes:
    """格式见 server/crates/osa/src/backup.rs 开头。"""
    start = data.index(b"\n", len(b"OSABAK1\n")) + 1
    ad, body = data[:start], data[start:]
    head = json.loads(ad.split(b"\n")[1])
    prefix, size = base64.b64decode(head["nonce"]), head["chunk"] + 16
    kdf = Scrypt(salt=base64.b64decode(head["salt"]), length=32, n=head["n"], r=head["r"], p=head["p"])
    aes = AESGCM(kdf.derive(passphrase.encode()))
    chunks = [body[i:i + size] for i in range(0, len(body), size)]
    return b"".join(aes.decrypt(prefix + struct.pack(">IB", i, i == len(chunks) - 1), c, ad) for i, c in enumerate(chunks))


def test_export_restore_restart(srv):
    keep = srv.make_bot("Keepme")
    info = srv.get("/api/backup")
    assert info["counts"]["bots"] >= 2 and info["staged"] is None and info["version"]
    started = info["started"]

    r = srv.http.post("/api/backup/export", json={"passphrase": "short"})
    assert r.status_code == 400 and "口令至少" in r.json()["detail"]
    r = srv.http.post("/api/backup/export", json={"passphrase": PASS})
    assert r.status_code == 200, r.text
    assert r.headers["content-disposition"].startswith('attachment; filename="osa-backup-')
    assert r.headers["x-backup-unreadable"] == "0"
    data = r.content
    assert data.startswith(b"OSABAK1\n")

    names = zipfile.ZipFile(io.BytesIO(decrypt(data, PASS))).namelist()
    assert {"backup.json", "secrets.json", "osa.db"} <= set(names)

    gone = srv.make_bot("AfterBackup")   # 恢复后应该没有了

    r = srv.http.put("/api/backup/restore", content=data, headers={"x-passphrase": b64("wrong passphrase")})
    assert r.status_code == 400 and "口令不对" in r.json()["detail"]
    r = srv.http.put("/api/backup/restore", content=b"", headers={"x-passphrase": b64(PASS)})
    assert r.status_code == 400
    r = srv.http.put("/api/backup/restore", content=data, headers={"x-passphrase": b64(PASS)})
    assert r.status_code == 200, r.text
    summary = r.json()
    assert summary["counts"]["bots"] == info["counts"]["bots"] and summary["format"] == 1
    assert srv.get("/api/backup")["staged"]["counts"] == summary["counts"]

    # 取消再重新上传
    assert srv.delete("/api/backup/restore") == {"ok": True}
    assert srv.get("/api/backup")["staged"] is None
    r = srv.http.post("/api/backup/restore/confirm")
    assert r.status_code == 400
    r = srv.http.put("/api/backup/restore", content=data, headers={"x-passphrase": b64(PASS)})
    assert r.status_code == 200

    time.sleep(1.1)   # started 精确到秒以下，保证重启后的不一样
    assert srv.post("/api/backup/restore/confirm") == {"restarting": True}

    def back():
        try:
            i = srv.http.get("/api/backup").json()
            return i if i["started"] != started else None
        except (httpx.HTTPError, ValueError):
            return None
    until(back, timeout=40, what="服务重启")
    names = [b["name"] for b in srv.get("/api/bots")["bots"]] if False else [b["name"] for b in srv.get("/api/bootstrap")["bots"]]
    assert "Keepme" in names and "AfterBackup" not in names
    assert srv.proc.poll() is None
    assert keep["id"] and gone["id"]
    olds = list(srv.data.glob("osa.db.before-restore-*"))
    assert olds, "原来的数据库要留一份"
