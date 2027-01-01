#!/usr/bin/env python3
"""从 MU5250 采两次只读快照，输出同一时间窗的增量。只依赖本机 Python 3 和 SSH。"""

import argparse
import subprocess

SNAPSHOT = r"""
snapshot() {
    echo "time $(cut -d' ' -f1 /proc/uptime)"
    awk '/^cpu[0-9]+ / {print "cpu", $1, $2,$3,$4,$5,$6,$7,$8,$9}' /proc/stat
    for name in mihomo sing-box mu5250d mu5250-ui ipacm; do
        for pid in $(pidof "$name" 2>/dev/null); do
            awk '{print "proc",$2,$1,$14+$15}' "/proc/$pid/stat" 2>/dev/null
        done
    done
    awk '/NET_RX:/ {print "netrx", $2,$3,$4,$5}' /proc/softirqs
    awk '{print "soft", $13,$1,$2,$3}' /proc/net/softnet_stat
    awk '$NF ~ /^(gsi|ipa|dwc3|pci0_wlan_ce_[237]|pci0_wlan_grp_dp_0)$/ {
        sub(/:$/, "", $1); print "irq",$1,$NF,$2,$3,$4,$5
    }' /proc/interrupts | while read tag irq name counts; do
        mask=$(cat "/proc/irq/$irq/smp_affinity_list" 2>/dev/null)
        echo "$tag $irq $name ${mask:--} $counts"
    done
    for dev in rmnet_ipa0 rmnet_data0 wlan2 usb0; do
        test -d "/sys/class/net/$dev" || continue
        echo "index $dev $(cat /sys/class/net/$dev/ifindex)"
        awk -v dev="$dev:" '$1==dev {print "dev",dev,$2,$3,$4,$5,$10,$11,$12,$13}' /proc/net/dev
        tc -s qdisc show dev "$dev" 2>/dev/null | awk -v d="$dev" '
            / root / {root=1; next}
            root && /Sent/ {gsub(",", "", $7); print "qdrop",d,$7;exit}'
    done
    ethtool -S rmnet_data0 2>/dev/null | awk '
        /Coalescing packets received:|Coalesced packets:|Uplink priority packets:|Checksum validation failed:/ {
            n=$NF; sub(/:.*/, ""); sub(/^ +/, ""); gsub(/ /,"_"); print "rmnet", $1,n}'
    awk '/->/ {p=$1}
        /^num_ipv[46]_bytes=/ && p ~ /WLAN|USB/ && p ~ /Q6_/ {
            split($1,v,"="); print "ipa",p,v[1],v[2]
        }' /sys/kernel/debug/ipa/hw_stats/tethering 2>/dev/null
    for z in /sys/class/thermal/thermal_zone*; do
        read name < "$z/type" || continue
        case "$name" in
            cpuss-0|mdmss-0|sys-therm-1|sys-therm-2|sys-therm-4)
                echo "temp $name $(cat "$z/temp")" ;;
        esac
    done
}
snapshot
echo ---
sleep "$1"
snapshot
"""


def parse(sample):
    data = {}
    for line in sample.splitlines():
        tag, *fields = line.split()
        if tag == "time":
            data[tag] = float(fields[0])
        elif tag == "soft":
            cpu, *values = fields
            data[f"soft cpu{int(cpu, 16)}"] = [int(x, 16) for x in values]
        else:
            key_count = {"netrx": 0, "irq": 3, "ipa": 2, "proc": 2}.get(tag, 1)
            key = " ".join([tag] + fields[:key_count])
            data[key] = [int(x) for x in fields[key_count:]]
    return data


def report(before, after):
    elapsed = after["time"] - before["time"]
    if elapsed <= 0 or before.keys() != after.keys():
        raise SystemExit("设备或采样项发生变化，请在接口稳定后重测")
    if any(before[k] != after[k] for k in before if k.startswith("index ")):
        raise SystemExit("接口重建，请重测")
    cpus = [k for k in after if k.startswith("cpu ")]
    ticks = sum(sum(after[k]) - sum(before[k]) for k in cpus) / len(cpus)
    print(f"采样 {elapsed:.2f} 秒，IRQ 和 NET_RX 按 CPU0–3 排列，流量单位为字节")
    for key, end in after.items():
        if key == "time":
            continue
        start = before[key]
        if key.startswith("temp "):
            print(f"{key}  {start[0]/1000:.1f} → {end[0]/1000:.1f} °C")
            continue
        delta = [y - x for x, y in zip(start, end)]
        if key.startswith("index "):
            continue
        if any(x < 0 for x in delta):
            print(key, "计数回退，跳过")
        elif key.startswith("cpu "):
            total = sum(delta)
            if total:
                busy = total - delta[3] - delta[4]
                print(f"{key.split()[1]}  忙碌 {busy/total:.1%}  软中断 {delta[6]/total:.1%}")
        elif key.startswith("proc ") and ticks > 0:
            print(f"{key}  占用 {delta[0]/ticks:.1%}（单核为 100%）")
        elif key.startswith("irq "):
            _, irq, name, mask = key.split()
            print(f"IRQ {irq} {name} 请求 CPU {mask}，实际增量", *delta)
        elif key.startswith("soft "):
            print(key, f"处理 {delta[0]}  丢包 {delta[1]}  预算耗尽 {delta[2]}")
        elif key.startswith("dev "):
            print(key, f"收 {delta[0]} B / {delta[1]} 包，错误 {delta[2]}，丢弃 {delta[3]}",
                  f"发 {delta[4]} B / {delta[5]} 包，错误 {delta[6]}，丢弃 {delta[7]}")
        elif key.startswith("ipa ") and not any(delta):
            continue
        else:
            print(key, *delta)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="root@192.168.0.1")
    parser.add_argument("--seconds", type=int, default=30)
    args = parser.parse_args()
    if not 1 <= args.seconds <= 3600:
        parser.error("采样时间应在 1–3600 秒内")
    output = subprocess.check_output(
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5", "--", args.host,
         "sh", "-s", "--", str(args.seconds)],
        input=SNAPSHOT, text=True, timeout=args.seconds + 30,
    )
    report(*(parse(s) for s in output.split("---\n")))


if __name__ == "__main__":
    main()
