"""Descriptor-relative reads of protected Owner-profile files."""

import os
import stat
from contextlib import contextmanager


DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
ROOT_UID = 0


def input_relative_path(root, path):
    if (root.anchor != "/" or len(root.parts) < 2 or ".." in root.parts
            or path.anchor != "/" or ".." in path.parts or path == root
            or not path.is_relative_to(root)):
        raise ValueError(f"Expected an absolute input file inside {root}")
    return path.relative_to(root)


def check_directory(fd):
    info = os.fstat(fd)
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != ROOT_UID or info.st_mode & 0o022:
        raise ValueError("Build input requires protected, root-owned directories")


def is_protected_file(info):
    return (stat.S_ISREG(info.st_mode) and info.st_uid == ROOT_UID
            and info.st_nlink == 1 and not info.st_mode & 0o022)


def _open_entry(directory, requested, *, folder):
    """Resolve a single existing entry under an already checked directory."""
    with os.scandir(directory) as entries:
        entry = next((item for item in entries if item.name == requested), None)
        if entry is None:
            raise FileNotFoundError(requested)
        before = entry.stat(follow_symlinks=False)
        if stat.S_ISLNK(before.st_mode):
            raise OSError("Symlinks are not allowed in protected paths")
        if folder:
            if not stat.S_ISDIR(before.st_mode):
                raise NotADirectoryError(requested)
        elif not is_protected_file(before):
            raise ValueError("Expected a protected regular file with one link")
        # Only the exact entry selected from this directory can be opened.
        # O_NOFOLLOW also refuses a link substituted after the lstat.
        fd = os.open(entry.name, DIR_FLAGS if folder else FILE_FLAGS, dir_fd=directory)
    try:
        after = os.fstat(fd)
        if not os.path.samestat(before, after):
            raise ValueError("Protected entry changed during open")
        if folder:
            check_directory(fd)
        elif not is_protected_file(after):
            raise ValueError("Protected file permissions changed during open")
        return fd
    except BaseException:
        os.close(fd)
        raise


@contextmanager
def open_protected_file(path):
    if path.anchor != "/" or len(path.parts) < 2 or ".." in path.parts:
        raise ValueError("Expected an absolute protected file path")
    directory = os.open("/", DIR_FLAGS)
    try:
        check_directory(directory)
        for name in path.parts[1:-1]:
            child = _open_entry(directory, name, folder=True)
            os.close(directory)
            directory = child
        with os.fdopen(_open_entry(directory, path.name, folder=False), "rb") as file:
            yield file
    finally:
        os.close(directory)


def open_input(root, path):
    input_relative_path(root, path)
    return open_protected_file(path)
