"""Descriptor-relative reads of protected Owner-profile build inputs."""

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


@contextmanager
def open_input(root, path):
    relative = input_relative_path(root, path)
    directory = os.open("/", DIR_FLAGS)
    try:
        check_directory(directory)
        for name in (*root.parts[1:], *relative.parts[:-1]):
            child = os.open(name, DIR_FLAGS, dir_fd=directory)
            os.close(directory)
            directory = child
            check_directory(directory)
        with os.fdopen(os.open(relative.name, FILE_FLAGS, dir_fd=directory), "rb") as file:
            yield file
    finally:
        os.close(directory)
