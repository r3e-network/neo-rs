package main

import (
	"encoding/hex"
	"errors"

	"github.com/nspcc-dev/neo-go/pkg/core"
	"github.com/nspcc-dev/neo-go/pkg/core/block"
	"github.com/nspcc-dev/neo-go/pkg/core/mempool"
	"github.com/nspcc-dev/neo-go/pkg/core/storage"
	"github.com/nspcc-dev/neo-go/pkg/core/transaction"
	"github.com/nspcc-dev/neo-go/pkg/crypto/hash"
	gio "github.com/nspcc-dev/neo-go/pkg/io"
	"github.com/nspcc-dev/neo-go/pkg/util"
)

func handleMempoolSim(req map[string]any) map[string]any {
	hf := getString(req, "hardfork", "huyao")
	maxTx := int(getInt64(req, "max_transactions", 50_000))
	if maxTx <= 0 {
		maxTx = 50_000
	}
	bc, _, cfg, _, err := newChain(hf)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	cfg.SkipBlockVerification = true
	cfg.MemPoolSize = maxTx
	// Recreate chain with SkipBlockVerification=true so synthetic test blocks persist cleanly.
	mem := storage.NewMemoryStore()
	bc, err = core.NewBlockchain(mem, cfg, nopLogger)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	go bc.Run()
	defer bc.Close()
	pool := mempool.New(maxTx, false, nil)

	// Persist optional initial blocks.
	prevHash := bc.GetHeaderHash(0)
	nextIdx := uint32(1)
	if blocksRaw, ok := req["blocks"].([]any); ok {
		for _, item := range blocksRaw {
			spec, ok := item.(map[string]any)
			if !ok {
				continue
			}
			ts := uint64(getInt64(spec, "timestamp", int64(defaultTimestampMs+uint64(nextIdx)*15000)))
			primary := byte(getInt64(spec, "primary_index", 0))
			b := buildPersistingBlock(cfg, prevHash, nextIdx, ts)
			b.PrimaryIndex = primary
			if err := attachTxsFromSpec(b, spec); err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			if err := bc.AddBlock(b); err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			prevHash = b.Hash()
			nextIdx++
		}
	}

	results := make([]any, 0)
	if stepsRaw, ok := req["steps"].([]any); ok {
		for _, item := range stepsRaw {
			step, ok := item.(map[string]any)
			if !ok {
				continue
			}
			action := getString(step, "action", "")
			switch action {
			case "try_add":
				raw, err := hex.DecodeString(getString(step, "tx_hex", ""))
				if err != nil {
					return map[string]any{"harness_error": err.Error()}
				}
				tx := &transaction.Transaction{}
				br := gio.NewBinReaderFromBuf(raw)
				tx.DecodeBinary(br)
				if br.Err != nil {
					results = append(results, map[string]any{"action": "try_add", "result": "Invalid"})
					continue
				}
				res := "Succeed"
				if err := bc.PoolTx(tx, pool); err != nil {
					res = mapMempoolErr(err)
				}
				results = append(results, map[string]any{"action": "try_add", "result": res})
			case "persist_block":
				ts := uint64(getInt64(step, "timestamp", int64(defaultTimestampMs+uint64(nextIdx)*15000)))
				b := buildPersistingBlock(cfg, prevHash, nextIdx, ts)
				if err := attachTxsFromSpec(b, step); err != nil {
					return map[string]any{"harness_error": err.Error()}
				}
				if err := bc.AddBlock(b); err != nil {
					return map[string]any{"harness_error": err.Error()}
				}
				prevHash = b.Hash()
				// Drop committed / stale transactions from mempool.
				committed := make(map[util.Uint256]struct{}, len(b.Transactions))
				for _, tx := range b.Transactions {
					committed[tx.Hash()] = struct{}{}
				}
				pool.RemoveStale(func(tx *transaction.Transaction) bool {
					if _, done := committed[tx.Hash()]; done {
						return false
					}
					return bc.VerifyTx(tx) == nil
				}, bc)
				results = append(results, map[string]any{"action": "persist_block", "index": int(nextIdx)})
				nextIdx++
			case "sorted_verified":
				maxCount := int(getInt64(step, "max_count", -1))
				txs := pool.GetVerifiedTransactions()
				if maxCount >= 0 && maxCount < len(txs) {
					txs = txs[:maxCount]
				}
				hashes := make([]string, 0, len(txs))
				for _, tx := range txs {
					hashes = append(hashes, uint256ToDisplay(tx.Hash()))
				}
				results = append(results, map[string]any{"action": "sorted_verified", "hashes": hashes})
			case "snapshot_state":
				txs := pool.GetVerifiedTransactions()
				vh := make([]string, 0, len(txs))
				for _, tx := range txs {
					vh = append(vh, uint256ToDisplay(tx.Hash()))
				}
				results = append(results, map[string]any{
					"action":            "snapshot_state",
					"count":             pool.Count(),
					"verified_count":    len(txs),
					"unverified_count":  0,
					"verified_hashes":   vh,
					"unverified_hashes": []string{},
				})
			default:
				return map[string]any{"harness_error": "unknown mempool_sim action: " + action}
			}
		}
	}
	return map[string]any{"results": results}
}

func attachTxsFromSpec(b *block.Block, spec map[string]any) error {
	rawList, ok := spec["txs"].([]any)
	if !ok {
		return nil
	}
	txHashes := make([]util.Uint256, 0, len(rawList))
	for _, x := range rawList {
		raw, err := hex.DecodeString(x.(string))
		if err != nil {
			return err
		}
		tx := &transaction.Transaction{}
		br := gio.NewBinReaderFromBuf(raw)
		tx.DecodeBinary(br)
		if br.Err != nil {
			return br.Err
		}
		b.Transactions = append(b.Transactions, tx)
		txHashes = append(txHashes, tx.Hash())
	}
	if len(txHashes) > 0 {
		b.MerkleRoot = hash.CalcMerkleRoot(txHashes)
	}
	return nil
}

func mapMempoolErr(err error) string {
	switch {
	case err == nil:
		return "Succeed"
	case errors.Is(err, mempool.ErrDup), errors.Is(err, core.ErrAlreadyExists):
		return "AlreadyInPool"
	case errors.Is(err, mempool.ErrOOM):
		return "OutOfMemory"
	case errors.Is(err, mempool.ErrConflict), errors.Is(err, mempool.ErrConflictsAttribute), errors.Is(err, mempool.ErrOracleResponse), errors.Is(err, core.ErrMemPoolConflict):
		return "HasConflicts"
	case errors.Is(err, mempool.ErrInsufficientFunds), errors.Is(err, core.ErrInsufficientFunds), errors.Is(err, core.ErrTxSmallNetworkFee):
		return "InsufficientFunds"
	default:
		return mapTxErr(err)
	}
}
