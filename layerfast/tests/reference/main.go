// Runs the code this project replaces, for the tests to compare with.
//
//	reference diff  UPPER LOWER...   the tar BuildKit writes, to stdout
//	reference apply DIR LOWER...     containerd's unpacking, from stdin
package main

import (
	"context"
	"fmt"
	"os"
	"strings"

	"github.com/containerd/containerd/v2/core/mount"
	"github.com/containerd/containerd/v2/pkg/archive"
	"github.com/containerd/containerd/v2/pkg/archive/compression"
	"github.com/moby/buildkit/util/overlay"
)

func run() error {
	ctx, dir, lower := context.Background(), os.Args[2], os.Args[3:]
	if os.Args[1] == "diff" {
		var m []mount.Mount
		if len(lower) == 1 {
			m = []mount.Mount{{Type: "bind", Source: lower[0], Options: []string{"ro", "rbind"}}}
		} else if len(lower) > 1 {
			m = []mount.Mount{{Type: "overlay", Source: "overlay", Options: []string{"lowerdir=" + strings.Join(lower, ":")}}}
		}
		return overlay.WriteUpperdir(ctx, os.Stdout, dir, m)
	}
	r, err := compression.DecompressStream(os.Stdin)
	if err != nil {
		return err
	}
	_, err = archive.Apply(ctx, dir, r, archive.WithConvertWhiteout(archive.OverlayConvertWhiteout), archive.WithParents(lower))
	return err
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
