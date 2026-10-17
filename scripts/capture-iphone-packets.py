"""Bounded USB iPhone pcapd capture with device timestamps and no payload logging.

Run with research/tools/iphone-capture-venv/Scripts/python.exe. PCAP contains
phone-side mirrored packets, not radio retries or HomePod decoder/buffer state.
"""
import argparse
import asyncio
import csv
from collections import Counter
from datetime import datetime, timezone
import importlib.metadata
import ipaddress
import json
import os
from pathlib import Path
import time

from pymobiledevice3 import usbmux
from pymobiledevice3.lockdown import create_using_usbmux
from pymobiledevice3.services.pcapd import PcapdService


def utc_now():
    return datetime.now(timezone.utc).isoformat()


def local_network_packet(data):
    """Retain local unicast and multicast without selecting an AirPlay port."""
    if len(data) < 14:
        return True
    ether_type = int.from_bytes(data[12:14], "big")
    if ether_type == 0x0800 and len(data) >= 34:
        source = ipaddress.ip_address(data[26:30])
        target = ipaddress.ip_address(data[30:34])
        return source.is_private and target.is_private or source.is_multicast or target.is_multicast
    if ether_type == 0x86dd and len(data) >= 54:
        source = ipaddress.ip_address(data[22:38])
        target = ipaddress.ip_address(data[38:54])
        return (source.is_private and target.is_private or source.is_multicast or target.is_multicast
                or data[22:30] == data[38:46])  # Local global-address peers sharing a /64.
    return True  # Retain non-IP control packets such as ARP.


async def capture(directory, seconds, serial, local_only, stop_file):
    directory.mkdir(parents=True, exist_ok=True)
    capture_path = directory / "iphone.pcapng"
    metadata_path = directory / "iphone-capture.json"
    if capture_path.exists() or metadata_path.exists():
        raise RuntimeError("Choose a fresh output directory; capture files already exist.")
    metadata = {"requested_seconds": seconds, "launched_utc": utc_now(),
                "pymobiledevice3_version": importlib.metadata.version("pymobiledevice3"),
                "connection": "USB", "status": "connecting", "packets_saved": 0,
                "capture_pid": os.getpid(),
                "packets_observed": 0, "packets_skipped_nonlocal": 0,
                "local_network_only": local_only,
                "timestamp_note": "PCAP preserves iPhone pcapd seconds/microseconds. PC receipt times are separate; USB delivery is not network transit latency.",
                "capture_note": "All phone interfaces are inspected to avoid selecting the wrong AirPlay interface. With local-only filtering, save private/local IPv4, private/link-local IPv6, IPv6 peers sharing a /64, multicast, and non-IP control traffic. This assumes peers on the current local network; other globally routed peers may be excluded. Analyze Bedroom traffic separately. pcapd provides no capture-loss counter here."}
    interfaces = Counter()

    def save_metadata():
        metadata["interfaces"] = dict(interfaces)
        metadata_path.write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")

    save_metadata()
    try:
        async with asyncio.timeout(30):
            devices = [device for device in await usbmux.list_devices() if device.is_usb]
            if serial:
                devices = [device for device in devices if device.serial == serial]
            if len(devices) != 1:
                raise RuntimeError(f"Expected one selected USB iPhone, found {len(devices)}.")
            lockdown = await create_using_usbmux(serial=devices[0].serial, connection_type="USB", pair_timeout=15)
        async with lockdown:
            metadata["device_identifier"] = lockdown.identifier
            metadata["ios_version"] = lockdown.product_version
            async def clock_sample():
                before = time.time_ns()
                device_time = await lockdown.get_value(key="TimeIntervalSince1970")
                after = time.time_ns()
                return {"device_unix_seconds": device_time,
                        "pc_before_unix_ns": before, "pc_after_unix_ns": after,
                        "note": "Clock query is bracketed by PC times; device value precision and service delay limit alignment accuracy."}

            metadata["clock_query_before_capture"] = await clock_sample()
            async with PcapdService(lockdown) as service:
                metadata.update(status="ready", started_utc=utc_now())
                save_metadata()
                print("iPhone packet service ready.", flush=True)
                last_flush = time.monotonic()

                async def packets():
                    nonlocal last_flush
                    async for packet in service.watch():
                        metadata["packets_observed"] += 1
                        # The installed writer otherwise falls back to PC wall time.
                        packet["timestamp"] = packet.seconds + packet.microseconds / 1_000_000
                        # Correct the library's synthetic Ethernet type for raw IPv6.
                        if (int(packet.protocol_family) == 30 and len(packet.data) >= 15
                                and packet.data[14] >> 4 == 6 and packet.data[12:14] == b"\x08\x00"):
                            packet["data"] = packet.data[:12] + b"\x86\xdd" + packet.data[14:]
                        if local_only and not local_network_packet(packet.data):
                            metadata["packets_skipped_nonlocal"] += 1
                            if time.monotonic() - last_flush >= 1:
                                save_metadata()
                                last_flush = time.monotonic()
                            continue
                        metadata["packets_saved"] += 1
                        interfaces[packet.interface_name] += 1
                        packet_rows.writerow([metadata["packets_saved"], packet.seconds,
                            packet.microseconds, time.time_ns(), time.perf_counter_ns(),
                            packet.interface_name, packet.unit, packet.io, len(packet.data),
                            packet.pid, packet.comm])
                        if metadata["packets_saved"] == 1:
                            metadata.update(first_packet_device_unix_seconds=packet.timestamp,
                                            first_packet_pc_received_utc=utc_now(), status="capturing")
                            save_metadata()
                            print("First iPhone packet received.", flush=True)
                        yield packet
                        if time.monotonic() - last_flush >= 1:
                            out_file.flush()
                            index_file.flush()
                            save_metadata()
                            last_flush = time.monotonic()

                with capture_path.open("xb") as out_file, (directory / "iphone-packet-index.csv").open("x", newline="", encoding="utf-8") as index_file:
                    packet_rows = csv.writer(index_file)
                    packet_rows.writerow(["packet_number", "device_seconds", "device_microseconds",
                        "pc_received_unix_ns", "pc_received_monotonic_ns", "interface_name",
                        "interface_unit", "direction_io", "frame_bytes", "process_id", "process_name"])
                    async def wait_for_stop():
                        while not stop_file.exists():
                            await asyncio.sleep(0.1)

                    writer_task = asyncio.create_task(service.write_to_pcap(out_file, packets()))
                    stop_task = asyncio.create_task(wait_for_stop()) if stop_file else None
                    tasks = [writer_task] + ([stop_task] if stop_task else [])
                    try:
                        done, _ = await asyncio.wait(tasks, timeout=seconds, return_when=asyncio.FIRST_COMPLETED)
                        if writer_task in done:
                            await writer_task
                            raise RuntimeError("iPhone packet stream ended before the requested duration.")
                        metadata.update(status="complete", end_reason=("requested_stop" if stop_task in done else "duration_elapsed"))
                    finally:
                        for task in tasks:
                            task.cancel()
                        await asyncio.gather(*tasks, return_exceptions=True)
                if not metadata["packets_saved"]:
                    raise RuntimeError("Packet service connected but no packets were received.")
                metadata["clock_query_after_capture"] = await clock_sample()
    except BaseException as error:
        metadata.update(status="failed", error=f"{type(error).__name__}: {error}")
        raise
    finally:
        metadata["completed_utc"] = utc_now()
        if capture_path.exists():
            metadata["capture_bytes"] = capture_path.stat().st_size
        save_metadata()
    print(f"Capture complete: {metadata['packets_saved']} packets.", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--seconds", type=int, default=180)
    parser.add_argument("--serial")
    parser.add_argument("--local-only", action="store_true", help="Save local-network traffic across all interfaces, excluding unrelated internet flows.")
    parser.add_argument("--stop-file", type=Path, help="Gracefully finish when this file is created; duration remains a hard limit.")
    args = parser.parse_args()
    if not 5 <= args.seconds <= 600:
        parser.error("Duration must be 5–600 seconds.")
    if args.stop_file and args.stop_file.exists():
        parser.error("Stop file already exists; choose a fresh session.")
    asyncio.run(capture(args.directory, args.seconds, args.serial, args.local_only, args.stop_file))
