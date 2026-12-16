"""Offline preflight for the Node SDK. Supply an approved tag and SHA-256."""
import argparse, hashlib, json, pathlib, re, tarfile

def verify(path, tag, digest):
    if not re.fullmatch("struct-sdk-typescript-v[0-9]+[.][0-9]+[.][0-9]+",tag):
        raise ValueError("unexpected tag")
    with path.open("rb") as f:
        if hashlib.file_digest(f,"sha256").hexdigest()!=digest:
            raise ValueError("digest mismatch")
        f.seek(0)
        with tarfile.open(fileobj=f,mode='r:gz') as t:
            members=[m for m in t if m.name=="package/package.json"]
            if len(members)!=1 or not members[0].isfile():
                raise ValueError("missing or ambiguous package manifest")
            pkg=json.load(t.extractfile(members[0]))
    if pkg["name"]!="@struct-ai/sdk" or pkg["version"]!=tag.removeprefix("struct-sdk-typescript-v") or pkg.get("private"):
        raise ValueError("package or version mismatch")
    return {"package":pkg["name"], "version":pkg["version"], "tag":tag, "sha256":digest}

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("file",type=pathlib.Path)
    p.add_argument("tag")
    p.add_argument("sha256")
    args=p.parse_args()
    print(json.dumps(verify(args.file,args.tag,args.sha256),indent=2))
