#!/usr/bin/env python3
"""Prints the `docker run` that Unraid makes of deploy/unraid.xml, one argument per line, for the checks.

usage: template.py IMAGE ROOT     ROOT stands in for /mnt
"""
import pathlib
import shlex
import sys
import xml.etree.ElementTree as ET

image, root = sys.argv[1:]
top = ET.parse(pathlib.Path(__file__).with_name("unraid.xml")).getroot()
args = ["-d", "--name", top.findtext("Name"), "--net", top.findtext("Network"), "-e", "HOST_OS=Unraid"]
for c in top.iter("Config"):
    value, target = (c.text or c.get("Default").split("|")[0]).strip(), c.get("Target")
    if not value:
        assert c.get("Required") == "false", f"{c.get('Name')} is required and has no value"
        continue
    match c.get("Type"):
        case "Port":
            args += ["-p", f"{value}:{target}/{c.get('Mode')}"]
        case "Path":
            assert value.startswith("/mnt/user/"), f"{value} exists only on some servers"
            args += ["-v", f"{value.replace('/mnt', root, 1)}:{target}:{c.get('Mode')}"]
        case "Variable":
            args += ["-e", f"{target}={value}"]
print(*args, *shlex.split(top.findtext("ExtraParams")), image, sep="\n")
