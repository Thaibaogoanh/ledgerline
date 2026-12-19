//go:build !linux

package agent

import (
	"fmt"
	"os"
)

// RequireTmpfs: only Linux is supported for secrets.
func RequireTmpfs(dir string) error {
	return fmt.Errorf("%s: secrets need a Linux tmpfs", dir)
}

// LockPodRoot: no flock here; the directory is still made.
func LockPodRoot(dir string) (*os.File, error) {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	return os.Open(dir)
}
