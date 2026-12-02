package main

import (
	"os"

	"golang.org/x/sys/unix"
)

func renameFileEntry(directory *os.File, oldName, newName string) error {
	fd := int(directory.Fd())
	return unix.RenameatxNp(fd, oldName, fd, newName, unix.RENAME_EXCL)
}
