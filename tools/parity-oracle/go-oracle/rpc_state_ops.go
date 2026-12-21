package main

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strconv"
	"strings"

	"github.com/nspcc-dev/neo-go/pkg/config"
	"github.com/nspcc-dev/neo-go/pkg/core"
	"github.com/nspcc-dev/neo-go/pkg/core/storage"
	"github.com/nspcc-dev/neo-go/pkg/encoding/fixedn"
	"github.com/nspcc-dev/neo-go/pkg/neorpc"
	"github.com/nspcc-dev/neo-go/pkg/network"
	"github.com/nspcc-dev/neo-go/pkg/services/rpcsrv"
)

func handleRpcBatch(req map[string]any, withStateRoot bool, pluginsMode bool) map[string]any {
	cfg, _, err := buildConfigFromReq(req)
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
	rootDisplays := make([]string, 0)
	zeroRoot := strings.Repeat("00", 32)
	zeroDisplay := "0x" + zeroRoot
	addPerBlock := func(idx uint32, hStr string) {
		entry := map[string]any{
			"index": int(idx),
			"hash":  hStr,
		}
		rootDisp := zeroDisplay
		if !pluginsMode {
			if withStateRoot {
				if sr, err := bc.GetStateRoot(idx); err == nil && sr != nil {
					entry["state_root"] = hex.EncodeToString(sr.Root.BytesBE())
					rootDisp = uint256ToDisplay(sr.Root)
				} else {
					entry["state_root"] = zeroRoot
				}
			} else {
				entry["state_root"] = zeroRoot
			}
		}
		rootDisplays = append(rootDisplays, rootDisp)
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
	srvCfg := network.ServerConfig{
		UserAgent: "/neo-go:0.124.0/",
		Net:       cfg.Magic,
		Addresses: []config.AnnounceableAddress{{Address: "127.0.0.1:0"}},
	}
	coreSrv, err := network.NewServer(srvCfg, bc, bc.GetStateSyncModule(), nopLogger)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	srv := rpcsrv.New(bc, rpcCfg, coreSrv, nil, nopLogger, errCh)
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
			resolved := resolveRpcPlaceholders(paramsRaw, responses, rootDisplays)
			rpcReq := &neorpc.Request{
				JSONRPC: neorpc.JSONRPCVersion,
				Method:  method,
				Params:  resolved,
				ID:      uint64(idx + 1),
			}
			resp, derr := safeDispatchRpc(dispatch, rpcReq)
			if derr != nil {
				code := -32000
				if strings.HasPrefix(derr.Error(), "neogo_rpc_panic:") {
					code = -32603
				}
				responses = append(responses, map[string]any{
					"jsonrpc": "2.0",
					"id":      idx + 1,
					"error":   map[string]any{"code": code, "message": derr.Error()},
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

func safeDispatchRpc(dispatch func(*neorpc.Request) (*neorpc.Response, error), req *neorpc.Request) (resp *neorpc.Response, derr error) {
	defer func() {
		if rec := recover(); rec != nil {
			resp = nil
			derr = fmt.Errorf("neogo_rpc_panic: %v", rec)
		}
	}()
	return dispatch(req)
}

func resolveRpcPlaceholders(params []any, responses []any, rootDisplays []string) []any {
	out := make([]any, 0, len(params))
	for _, p := range params {
		s, ok := p.(string)
		if !ok {
			out = append(out, p)
			continue
		}
		if strings.HasPrefix(s, "$ROOT:") {
			idx, err := strconv.Atoi(strings.TrimPrefix(s, "$ROOT:"))
			val := ""
			if err == nil && idx >= 0 && idx < len(rootDisplays) {
				val = rootDisplays[idx]
			}
			out = append(out, val)
		} else if strings.HasPrefix(s, "$SESSION:") {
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
