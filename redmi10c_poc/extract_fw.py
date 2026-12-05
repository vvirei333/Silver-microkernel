import zstandard, tarfile, os, sys
src=r"redmi10c_poc/out/redmi10c-firmware.tar.zst"
out=r"redmi10c_poc/out/fw"
os.makedirs(out, exist_ok=True)
d=zstandard.ZstdDecompressor()
with open(src,"rb") as f:
    with d.stream_reader(f) as r:
        with tarfile.open(fileobj=r, mode="r|") as t:
            for m in t:
                if m.isfile():
                    print(m.name, m.size)
                    if "focaltech" in m.name.lower() or "novatek" in m.name.lower():
                        t.extract(m, out)
