"""Shared parser for the $DD_SIM machine description (see src/sim.rs). Test use only."""
import os, shlex

def load():
    path = os.environ["DD_SIM"]
    disks, vols, glob = {}, {}, {"sys": "C", "pnp": []}
    for line in open(path):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        t = shlex.split(line)
        kv = dict(x.split("=", 1) for x in t[2:] if "=" in x)
        if t[0] == "disk":
            disks[int(t[1])] = kv
        elif t[0] == "vol":
            kv["_letter"] = t[1].upper()
            vols[t[1].upper()] = kv
        elif t[0] == "pnp":
            glob["pnp"].append(t[1])
        else:
            glob[t[0]] = t[1] if len(t) > 1 else ""
    return path, disks, vols, glob

def edit(fn):
    """fn(list_of_lines) -> list_of_lines, applied to the config file."""
    path = os.environ["DD_SIM"]
    lines = open(path).read().splitlines()
    open(path, "w").write("\n".join(fn(lines)) + "\n")

def set_disk_key(n, key, val):
    def f(lines):
        out = []
        for l in lines:
            t = l.split()
            if len(t) > 1 and t[0] == "disk" and t[1] == str(n):
                t = [x for x in t if not x.startswith(key + "=")]
                if val is not None:
                    t.append(f"{key}={val}")
                l = " ".join(t)
            out.append(l)
        return out
    edit(f)
