package main

import (
	"encoding/hex"
	"testing"

	"github.com/nspcc-dev/neo-go/pkg/core/block"
	gio "github.com/nspcc-dev/neo-go/pkg/io"
)

func TestVerifyHeaderDistinguishesSkippedHeight(t *testing.T) {
	run := func(index uint32) map[string]any {
		t.Helper()
		h := block.Header{Index: index, Timestamp: 1_700_000_000_000}
		buf := gio.NewBufBinWriter()
		h.EncodeBinary(buf.BinWriter)
		if buf.Err != nil {
			t.Fatal(buf.Err)
		}
		resp := blockResponse(t, map[string]any{
			"op":         "verify_header",
			"hardfork":   "huyao",
			"header_hex": hex.EncodeToString(buf.Bytes()),
		})
		if resp["deserialize_ok"] != true || resp["hash"] != uint256ToDisplay(h.Hash()) {
			t.Fatalf("header %d was not decoded as supplied: %v", index, resp)
		}
		return resp
	}
	// AddHeaders ignores height zero on a chain with a genesis block.
	skipped := run(0)
	if _, ok := skipped["verify_ok"]; ok || skipped["verification_skipped"] != "height_already_present" {
		t.Fatalf("skipping a stored height is not a validation verdict: %v", skipped)
	}
	// The same header at height one has an unknown predecessor and is
	// actually rejected. It must still contribute a negative verdict.
	rejected := run(1)
	if _, ok := rejected["verification_skipped"]; ok || rejected["verify_ok"] != false {
		t.Fatalf("expected a validation failure above the current tip: %v", rejected)
	}
}
