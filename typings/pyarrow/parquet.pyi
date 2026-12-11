"""Typed surface of ``pyarrow.parquet`` used by HARES (see ``pyarrow/__init__.pyi``)."""

from __future__ import annotations

from pathlib import Path
from types import TracebackType
from typing import Self

from pyarrow import Schema, Table

StrPath = str | Path


class ColumnChunkMetaData:
    dictionary_page_offset: int | None
    data_page_offset: int
    total_compressed_size: int


class RowGroupMetaData:
    def column(self, i: int) -> ColumnChunkMetaData: ...


class FileMetaData:
    num_row_groups: int

    def row_group(self, i: int) -> RowGroupMetaData: ...


class ParquetFile:
    schema_arrow: Schema
    metadata: FileMetaData

    def __init__(self, source: StrPath) -> None: ...
    def __enter__(self) -> Self: ...
    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None: ...


def write_table(
    table: Table,
    where: StrPath,
    *,
    compression: str | None = ...,
) -> None: ...


def read_table(source: StrPath) -> Table: ...
