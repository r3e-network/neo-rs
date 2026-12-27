package main

import (
	"encoding/hex"
	"reflect"
	"strings"
	"testing"

	gio "github.com/nspcc-dev/neo-go/pkg/io"
	"github.com/nspcc-dev/neo-go/pkg/vm/emit"
)

func blockResponse(t *testing.T, req map[string]any) map[string]any {
	t.Helper()
	resp := handleRequestSafe(req)
	if err, ok := resp["harness_error"]; ok {
		t.Fatal(err)
	}
	return resp
}

func TestExecBlockDefaultTimestamp(t *testing.T) {
	// Different empty-block timestamps can produce the same state root.
	// Observe the timestamp inside a synthetic transaction instead.
	sender := strings.Repeat("01", 20)
	tx, err := buildContainerTx(map[string]any{"signers": []any{map[string]any{"account": sender}}}, 1)
	if err != nil {
		t.Fatal(err)
	}
	script := gio.NewBufBinWriter()
	emit.Syscall(script.BinWriter, "System.Runtime.GetTime")
	tx.Script = script.Bytes()
	tx.SystemFee = 1_000_000
	run := func(req map[string]any, want string) {
		t.Helper()
		req["op"] = "exec_block"
		req["gas_balances"] = []any{map[string]any{"account": sender, "amount": "10000000"}}
		req["txs"] = []any{hex.EncodeToString(tx.Bytes())}
		result := blockResponse(t, req)["tx_results"].([]any)[0].(map[string]any)
		stack := []any{map[string]any{"t": "Integer", "v": want}}
		if result["vm_state"] != "HALT" || !reflect.DeepEqual(result["result_stack"], stack) {
			t.Fatalf("expected System.Runtime.GetTime to return %s, got %v", want, result)
		}
	}
	run(map[string]any{"timestamp": 1_700_000_012_345.0}, "1700000012345")
	run(map[string]any{}, "1700000000000")
}

func TestExecBlocksDefaults(t *testing.T) {
	for _, path := range []string{"chain", "seeded_batch"} {
		t.Run(path, func(t *testing.T) {
			run := func(req map[string]any) []any {
				req["op"] = "exec_blocks"
				if path == "seeded_batch" {
					req["seed_storage"] = []any{}
					req["mode"] = "batch"
				}
				if req["blocks"] == nil {
					req["blocks"] = []any{map[string]any{}, map[string]any{}}
				}
				return blockResponse(t, req)["per_block"].([]any)
			}
			explicit := run(map[string]any{
				"include_mpt": true,
				"blocks": []any{
					map[string]any{"timestamp": 1_700_000_015_000.0},
					map[string]any{"timestamp": 1_700_000_030_000.0},
				},
			})
			aliasOff := run(map[string]any{"with_mpt": false})
			off := run(map[string]any{"include_mpt": false, "with_mpt": true})
			if len(explicit) != 3 || len(off) != 3 || !reflect.DeepEqual(aliasOff, off) {
				t.Fatal("expected genesis and two blocks, with include_mpt overriding with_mpt")
			}
			zero := strings.Repeat("0", 64)
			for i, block := range explicit {
				root := block.(map[string]any)["state_root"].(string)
				if len(root) != 64 || root == zero || off[i].(map[string]any)["state_root"] != zero {
					t.Fatalf("unexpected state root at height %d with MPT enabled or disabled", i)
				}
			}
			if !reflect.DeepEqual(run(map[string]any{}), explicit) {
				t.Fatal("default chain must include state roots and use 15-second timestamp steps")
			}
			custom := run(map[string]any{"blocks": []any{map[string]any{"timestamp": 1_700_000_012_345.0}}})
			if custom[1].(map[string]any)["hash"] == explicit[1].(map[string]any)["hash"] {
				t.Fatal("explicit block timestamp was ignored")
			}
		})
	}
}
