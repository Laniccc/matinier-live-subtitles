"""The bundled sidecar entry point. No settings, databases, or Web bootstrap."""

from __future__ import annotations

import asyncio
import logging
import os
import sys
from contextlib import ExitStack


def main() -> int:
    logging.disable(logging.CRITICAL)
    try:
        if sys.platform != "win32" or len(sys.argv) not in (4, 6):
            return 2
        import msvcrt

        from .config import WindowsClock
        from .protocol import Reader
        from pathlib import Path

        if len(sys.argv) == 6:
            if sys.argv[4] != '--history':
                return 2
            from .history import run_history
            from .history_output import HistoryOutput
            for fd in (0, 1, 2):
                msvcrt.setmode(fd, os.O_BINARY)
            with os.fdopen(0, 'rb', buffering=0, closefd=False) as source, os.fdopen(1, 'wb', buffering=0, closefd=False) as sink:
                return asyncio.run(run_history(Reader(source), HistoryOutput(sink), Path(sys.argv[3]), sys.argv[5]))

        from .credentials import CredentialChannel
        from .ingress import Ingress, Output

        handles = tuple(int(value) for value in sys.argv[1:3])
        if len(set(handles)) != 2 or any(not 0 < item < 2**64 for item in handles):
            return 2
        for fd in (0, 1, 2):
            msvcrt.setmode(fd, os.O_BINARY)
        with ExitStack() as stack:
            business_in = stack.enter_context(os.fdopen(0, "rb", buffering=0, closefd=False))
            business_out = stack.enter_context(os.fdopen(1, "wb", buffering=0, closefd=False))
            requests = stack.enter_context(os.fdopen(msvcrt.open_osfhandle(handles[0], os.O_BINARY | os.O_WRONLY), "wb", buffering=0))
            responses = stack.enter_context(os.fdopen(msvcrt.open_osfhandle(handles[1], os.O_BINARY | os.O_RDONLY), "rb", buffering=0))
            for fd in (0, 1, 2, requests.fileno(), responses.fileno()):
                os.set_inheritable(fd, False)

            def make_runtime(config, epoch, clock, credentials, factory):
                from .publisher import DesktopPublisher
                from .runtime import DesktopRuntime

                return DesktopRuntime(
                    config, epoch, clock, credentials,
                    stack.enter_context(_repository(Path(sys.argv[3]))),
                    DesktopPublisher(epoch, lambda: clock.now_100ns() // 10000), factory,
                )

            child = Ingress(
                Reader(business_in), WindowsClock(), Output(business_out),
                lambda epoch: CredentialChannel(requests, responses, epoch),
                runtime_factory=make_runtime,
            )
            return asyncio.run(child.run())
    except BaseException:
        # The parent never publishes the contents of stderr.
        try:
            os.write(2, b"sidecar_failed\n")
        except OSError:
            pass
        return 71


from contextlib import contextmanager


@contextmanager
def _repository(path):
    from pathlib import Path
    from .persistence import DesktopRepository
    schema = (Path(__file__).resolve().parents[3] / 'desktop/sidecar/schema-v1.sql').read_text(encoding='utf-8')
    repo = DesktopRepository.open_local(path, schema)
    try:
        yield repo
    finally:
        repo.close()


if __name__ == "__main__":
    raise SystemExit(main())
