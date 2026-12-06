import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXTS = {".rs", ".js", ".html", ".css", ".py", ".sql", ".sh", ".ps1"}
EXCLUDE_DIRS = {"target", ".git", "docs", "vendor", "backups", "node_modules"}
EXCLUDE_FILES = {
    os.path.join("frontend", "static", "css", "tailwind.css"),
}

def excluded(path):
    rel = os.path.relpath(path, ROOT)
    parts = rel.split(os.sep)
    if any(p in EXCLUDE_DIRS for p in parts):
        return True
    return rel in EXCLUDE_FILES

totals = {}
files = {}
for dirpath, dirnames, filenames in os.walk(ROOT):
    dirnames[:] = [d for d in dirnames if d not in EXCLUDE_DIRS]
    for name in filenames:
        path = os.path.join(dirpath, name)
        ext = os.path.splitext(name)[1].lower()
        if ext not in EXTS or excluded(path):
            continue
        try:
            with open(path, "rb") as fh:
                n = sum(1 for _ in fh)
        except OSError:
            continue
        totals[ext] = totals.get(ext, 0) + n
        files.setdefault(ext, 0)
        files[ext] += 1

total = sum(totals.values())
for ext in sorted(totals, key=lambda e: -totals[e]):
    print(f"{ext:8} {files[ext]:5} files {totals[ext]:8} lines")
print(f"{'TOTAL':8} {sum(files.values()):5} files {total:8} lines")
