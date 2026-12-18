#!/usr/bin/env python3
"""Upload a local dataset directory to Azure Blob (Azurite or real) under <container>/<prefix>/...

Env: AZ_CONN (connection string) or AZ_ACCOUNT_URL + AZ_SAS. Never printed.
Usage: upload.py <local_dir> <container> <prefix>
"""
import os, sys, concurrent.futures as cf
from azure.storage.blob import BlobServiceClient, ContentSettings

def client():
    if os.environ.get("AZ_CONN"):
        return BlobServiceClient.from_connection_string(os.environ["AZ_CONN"])
    return BlobServiceClient(account_url=os.environ["AZ_ACCOUNT_URL"], credential=os.environ["AZ_SAS"])

local, container, prefix = sys.argv[1], sys.argv[2], sys.argv[3].strip("/")
svc = client()
cc = svc.get_container_client(container)
try:
    cc.create_container()
except Exception:
    pass
files = []
for root, _, names in os.walk(local):
    for n in names:
        if n.endswith(".parquet"):
            p = os.path.join(root, n)
            files.append((p, prefix + "/" + os.path.relpath(p, local)))

def up(item):
    p, name = item
    with open(p, "rb") as f:
        cc.upload_blob(name, f, overwrite=True, max_concurrency=1,
                       content_settings=ContentSettings(content_type="application/vnd.apache.parquet"))
    return os.path.getsize(p)

total = 0
with cf.ThreadPoolExecutor(int(os.environ.get("THREADS", "16"))) as ex:
    for i, n in enumerate(ex.map(up, files)):
        total += n
        if i % 1000 == 0:
            print(i, total, flush=True)
print("uploaded", len(files), "files", total, "bytes")
