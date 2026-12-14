import asyncio
import json
import pathlib
import struct
import sys

output = sys.stdout.buffer
sys.stdout = sys.stderr
runtime, adapter = sys.argv[1:]
sys.path.insert(0, str(pathlib.Path(runtime).parent))
from executor import ExecutionError, decode_task, load_adapter, result_text


def send(kind, text):
    body = json.dumps({"kind": kind, "text": result_text(text)}).encode()
    output.write(struct.pack("<I", len(body)) + body)
    output.flush()


async def main():
    async def report(text):
        send("note", text)

    try:
        task = decode_task(json.load(sys.stdin))
        execute = load_adapter(pathlib.Path(adapter))
        send("done", await execute(task, report))
    except ExecutionError as error:
        send("error", str(error))
    except Exception as error:
        send("error", f"执行器报错（{type(error).__name__}）；若已提交远端，请先核对状态")


asyncio.run(main())
