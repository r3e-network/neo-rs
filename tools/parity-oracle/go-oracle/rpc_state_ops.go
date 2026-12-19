package main

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"strconv"
	"strings"

	"github.com/nspcc-dev/neo-go/pkg/config"
	"github.com/nspcc-dev/neo-go/pkg/core"
	"github.com/nspcc-dev/neo-go/pkg/core/storage"
	"github.com/nspcc-dev/neo-go/pkg/encoding/fixedn"
	"github.com/nspcc-dev/neo-go/pkg/neorpc"
	"github.com/nspcc-dev/neo-go/pkg/services/rpcsrv"
)

func handleRpcBatch(req map[string]any, withStateRoot bool, pluginsMode bool) map[string]any {
	hf := getString(req, "hardfork", "huyao")
	cfg, _, err := buildConfig(hf)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	cfg.SkipBlockVerification = true
	cfg.StateRootInHeader = false

	mem := storage.NewMemoryStore()
	bc, err := core.NewBlockchain(mem, cfg, nopLogger)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	go bc.Run()
	defer bc.Close()

	genesisHash := bc.GetHeaderHash(0)
	perBlock := make([]any, 0)
	zeroRoot := strings.Repeat("00", 32)
	addPerBlock := func(idx uint32, hStr string) {
		entry := map[string]any{
			"index": int(idx),
			"hash":  hStr,
		}
		if !pluginsMode {
			if withStateRoot {
				if sr, err := bc.GetStateRoot(idx); err == nil && sr != nil {
					entry["state_root"] = hex.EncodeToString(sr.Root.BytesBE())
				} else {
					entry["state_root"] = zeroRoot
				}
			} else {
				entry["state_root"] = zeroRoot
			}
		}
		perBlock = append(perBlock, entry)
	}

	// Note: neo-go runs persist synchronously when calling bc.AddBlock in single-node mode.
	addPerBlock(0, uint256ToDisplay(genesisHash))

	prevHash := genesisHash
	if blocksRaw, ok := req["blocks"].([]any); ok {
		for i, item := range blocksRaw {
			spec, ok := item.(map[string]any)
			if !ok {
				continue
			}
			idx := uint32(i + 1)
			ts := uint64(getInt64(spec, "timestamp", int64(defaultTimestampMs+uint64(idx)*15000)))
			primary := byte(getInt64(spec, "primary_index", 0))
			b := buildPersistingBlock(cfg, prevHash, idx, ts)
			b.PrimaryIndex = primary
			if err := attachTxsFromSpec(b, spec); err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			if err := bc.AddBlock(b); err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			prevHash = b.Hash()
			addPerBlock(idx, uint256ToDisplay(prevHash))
		}
	}

	rpcCfg := config.RPC{
		SessionEnabled:          true,
		MaxGasInvoke:            fixedn.Fixed8(20_000_000_000),
		MaxIteratorResultItems:  100,
		MaxFindResultItems:      100,
		MaxFindStorageResultItems: 100,
		MaxNEP11Tokens:          1000,
		MempoolSubscriptionsEnabled: true,
	}
	errCh := make(chan error, 4)
	srv := rpcsrv.New(bc, rpcCfg, nil, nil, nopLogger, errCh)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	events := make(chan neorpc.Notification, 16)
	dispatch := srv.RegisterLocal(ctx, events)

	responses := make([]any, 0)
	if callsRaw, ok := req["calls"].([]any); ok {
		for idx, item := range callsRaw {
			call, ok := item.(map[string]any)
			if !ok {
				continue
			}
			method := getString(call, "method", "")
			paramsRaw, _ := call["params"].([]any)
			resolved := resolveRpcPlaceholders(paramsRaw, responses)
			rpcReq := &neorpc.Request{
				JSONRPC: neorpc.JSONRPCVersion,
				Method:  method,
				Params:  resolved,
				ID:      uint64(idx + 1),
			}
			resp, derr := dispatch(rpcReq)
			if derr != nil {
				responses = append(responses, map[string]any{
					"jsonrpc": "2.0",
					"id":      idx + 1,
					"error":   map[string]any{"code": -32000, "message": derr.Error()},
				})
				continue
			}
			var asMap map[string]any
			if b, merr := json.Marshal(resp); merr == nil {
				_ = json.Unmarshal(b, &asMap)
			}
			if asMap == nil {
				asMap = map[string]any{}
			}
			responses = append(responses, asMap)
		}
	}

	return map[string]any{
		"per_block": perBlock,
		"responses": responses,
	}
}

func resolveRpcPlaceholders(params []any, responses []any) []any {
	out := make([]any, 0, len(params))
	for _, p := range params {
		s, ok := p.(string)
		if !ok {
			out = append(out, p)
			continue
		}
		if strings.HasPrefix(s, "$SESSION:") {
			idx, err := strconv.Atoi(strings.TrimPrefix(s, "$SESSION:"))
			val := ""
			if err == nil && idx >= 0 && idx < len(responses) {
				if rm, ok := responses[idx].(map[string]any); ok {
					if res, ok := rm["result"].(map[string]any); ok {
						if sid, ok := res["session"].(string); ok {
							val = sid
						}
					}
				}
			}
			out = append(out, val)
		} else if strings.HasPrefix(s, "$ITER:") {
			idx, err := strconv.Atoi(strings.TrimPrefix(s, "$ITER:"))
			val := ""
			if err == nil && idx >= 0 && idx < len(responses) {
				if rm, ok := responses[idx].(map[string]any); ok {
					if res, ok := rm["result"].(map[string]any); ok {
						if stk, ok := res["stack"].([]any); ok && len(stk) > 0 {
							if first, ok := stk[0].(map[string]any); ok {
								if id, ok := first["id"].(string); ok {
									val = id
								}
							}
						}
					}
				}
			}
			out = append(out, val)
		} else {
			out = append(out, p)
		}
	}
	return out
}
