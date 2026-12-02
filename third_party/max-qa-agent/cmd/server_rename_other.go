//go:build !darwin && !linux

package main

import (
	"errors"
	"os"
)

func renameFileEntry(directory *os.File, oldName, newName string) error {
	return errors.New("non-overwriting rename is supported on macOS and Linux only")
}
