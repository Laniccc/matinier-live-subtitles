"""Read-only recovery, with no capture, credential or provider dependencies."""
import re
from .config import control_message
from .persistence import DesktopRepository, StorageError
from .snapshot import Snapshot, SnapshotError


async def serve_history(reader, output, repository, session, worker):
    if not re.fullmatch(r'[0-9a-f]{32}', session):
        return 2
    epoch = bytes.fromhex(session)
    snapshot = Snapshot(repository, session)
    try:
        repository.generation(session)
        while True:
            request = await worker(reader.read)
            if request is None:
                return 0
            if reader.epoch != epoch or not isinstance(request, dict):
                return 2
            command, content = control_message(request)
            if command == 'cancel':
                return 0
            def wrap(data):
                return dict(protocol_version=2, epoch=session, sequence=2**64-1, kind='snapshot_page', data=data)
            try:
                if command == 'snapshot':
                    kind = 'snapshot_page'
                    data = snapshot.page(content['generation'], content['cursor'], wrap)
                elif command == 'text_chunk':
                    kind = 'text_chunk'
                    data = snapshot.chunk(content['generation'], content['reference'], content['offset'])
                else:
                    return 2
                await output.emit(epoch, kind, data=data)
            except SnapshotError:
                await output.emit(epoch, 'error', code='snapshot_stale')
    except StorageError:
        await output.emit(epoch, 'error', code='snapshot_stale')
        return 2
    finally:
        reader.release()


async def run_history(reader, output, path, session):
    import asyncio
    repository = DesktopRepository.open_history(path)
    try:
        return await serve_history(reader, output, repository, session, asyncio.to_thread)
    finally:
        repository.close()
