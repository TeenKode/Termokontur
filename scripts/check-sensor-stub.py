"""Fail the pinned C3 build if the pre-flash heartbeat references non-RTC/ROM symbols."""
from pathlib import Path
import re
import subprocess

def guard(build):
    cache=(build/"CMakeCache.txt").read_text()
    def tool(name):
        return re.search(rf"^CMAKE_{name}:FILEPATH=(.+)$",cache,re.M)[1]
    elf=build/"firmware.elf"
    obj=build/"src/sleep_led.cpp.o"
    symbols=subprocess.check_output([tool("NM"),"-n",elf],text=True)
    addresses={name:int(addr,16) for addr,name in re.findall(
        r"^([\da-f]+) [\w] (\S+)$",symbols,re.M)}
    def retained(addr):
        return 0x50000000<=addr<0x50002000 or 0x40000000<=addr<0x40060000
    reloc=subprocess.check_output([tool("OBJDUMP"),"-r",obj],text=True)
    sections=re.findall(r"RELOCATION RECORDS FOR \[\.rtc\.text[^\]]*\]:\n(.*?)(?:\n\n|\Z)",reloc,re.S)
    assert sections
    seen=set()
    for section in sections:
        for kind,name in re.findall(r"^[\da-f]+ (R_RISCV_\w+)\s+(\S+)$",section,re.M):
            if name=="*ABS*" or kind in {"R_RISCV_BRANCH","R_RISCV_RVC_BRANCH","R_RISCV_JAL","R_RISCV_RVC_JUMP"} and re.fullmatch(r"\.L\d+",name):
                continue
            assert name in addresses and retained(addresses[name]), (kind,name)
            seen.add(name)
    assert {"esp_wake_stub_sleep","esp_rom_delay_us","esp_wake_stub_get_wakeup_cause"}<=seen
    # Include SDK callees and the compiler's arithmetic helpers in the linked
    # image. A new indirect jump that can't be proved safe fails closed.
    asm=subprocess.check_output([tool("OBJDUMP"),"-dj",".rtc.text",elf],text=True)
    for line in asm.splitlines():
        if re.search(r"\t(?:jalr?|jr|j)\s+",line):
            target=re.search(r"\b([\da-f]{8}) <",line)
            assert target and retained(int(target[1],16)),line
    print(f"RTC wake stub: {len(seen)} linked code/data references verified in C3 ROM/RTC")
