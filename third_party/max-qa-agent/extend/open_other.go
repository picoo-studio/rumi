//go:build !unix

package extend

import "os"

func readOpenFlags() int { return os.O_RDONLY }

func hasMultipleLinks(info os.FileInfo) bool { return false }
