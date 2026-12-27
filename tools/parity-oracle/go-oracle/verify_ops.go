package main

import (
	"bytes"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"math/big"

	"github.com/nspcc-dev/neo-go/pkg/config"
	"github.com/nspcc-dev/neo-go/pkg/core"
	"github.com/nspcc-dev/neo-go/pkg/core/block"
	"github.com/nspcc-dev/neo-go/pkg/core/fee"
	"github.com/nspcc-dev/neo-go/pkg/core/storage"
	"github.com/nspcc-dev/neo-go/pkg/core/transaction"
	"github.com/nspcc-dev/neo-go/pkg/encoding/bigint"
	gio "github.com/nspcc-dev/neo-go/pkg/io"
	"github.com/nspcc-dev/neo-go/pkg/smartcontract/scparser"
	"github.com/nspcc-dev/neo-go/pkg/vm/opcode"
	"github.com/nspcc-dev/neo-go/pkg/vm/stackitem"
)

func handleCapabilities() map[string]any {
	return map[string]any{
		"client":            "neo-go",
		"version":           "0.125.0",
		"hardfork_schedule": true,
		"hardforks": []string{
			"pre_aspidochelone", "aspidochelone", "basilisk", "cockatrice",
			"domovoi", "echidna", "faun", "gorgon", "huyao",
		},
		"ops": []string{
			"capabilities", "native_surface", "exec_script", "exec_trace", "exec_block", "exec_blocks",
			"parse_manifest", "verify_signer", "verify_tx", "verify_header",
			"p2p_decode", "dbft_decode", "consensus_fsm", "mempool_sim",
			"oracle_filter", "oracle_policy", "rpc_batch", "state_rpc_batch",
			"plugins_rpc_batch",
		},
	}
}

func handleVerifySigner(req map[string]any) map[string]any {
	raw, err := hex.DecodeString(getString(req, "signer_hex", ""))
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	var s transaction.Signer
	br := gio.NewBinReaderFromBuf(raw)
	s.DecodeBinary(br)
	if br.Err != nil {
		return map[string]any{"ok": false, "error": br.Err.Error()}
	}
	if br.Len() != 0 {
		return map[string]any{"ok": false, "error": "trailing bytes in signer"}
	}
	bw := gio.NewBufBinWriter()
	s.EncodeBinary(bw.BinWriter)
	if bw.Err != nil {
		return map[string]any{"ok": false, "error": bw.Err.Error()}
	}
	return map[string]any{
		"ok":            true,
		"roundtrip_hex": hex.EncodeToString(bw.Bytes()),
	}
}

func handleVerifyTx(req map[string]any) map[string]any {
	hf := getString(req, "hardfork", "huyao")
	txRaw, err := hex.DecodeString(getString(req, "tx_hex", ""))
	if err != nil {
		return map[string]any{"deserialize_ok": false, "error": err.Error()}
	}
	tx := &transaction.Transaction{}
	br := gio.NewBinReaderFromBuf(txRaw)
	tx.DecodeBinary(br)
	if br.Err != nil {
		return map[string]any{"deserialize_ok": false, "error": br.Err.Error()}
	}
	if br.Len() != 0 {
		return map[string]any{"deserialize_ok": false, "error": "trailing bytes in transaction"}
	}

	bc, mem, cfg, _, err := newChain(hf)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	_ = mem

	// Optional block_index override in Ledger CurrentBlock key ([12]).
	blockIdx := uint32(getInt64(req, "block_index", 0))
	if blockIdx > 0 {
		h := bc.GetHeaderHash(0)
		his := stackitem.NewStruct([]stackitem.Item{
			stackitem.NewByteArray(h.BytesBE()),
			stackitem.NewBigInteger(big.NewInt(int64(blockIdx))),
		})
		enc, _ := stackitem.Serialize(his)
		_ = mem.PutChangeSet(nil, map[string][]byte{
			string(makeStorageKey(-4, []byte{12})): enc,
		})
	}
	if err := seedStorage(mem, req); err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	if err := seedBalancesAndBlocks(mem, req); err != nil {
		return map[string]any{"harness_error": err.Error()}
	}

	// Calculate network fee using neo-go's fee.Calculate + Policy feePerByte.
	var netFeeVal any = "error"
	if nf, ok := calcTxNetworkFee(bc, cfg, tx); ok {
		netFeeVal = nf
	}

	// State-independent checks.
	indep := verifyTxIndependent(tx, cfg)
	dep := indep
	if indep == "Succeed" {
		// Re-open chain over seeded mem store so native caches reflect updates.
		bcCheck, err := core.NewBlockchain(mem, cfg, nopLogger)
		if err != nil {
			dep = mapTxErr(err)
		} else if err := bcCheck.VerifyTx(tx); err != nil {
			dep = mapTxErr(err)
		} else if netFeeVal == "error" {
			dep = "Invalid"
		} else if nf, ok := netFeeVal.(int64); ok && tx.NetworkFee < nf {
			dep = "InsufficientFunds"
		}
	}

	return map[string]any{
		"deserialize_ok":    true,
		"hash":              uint256ToDisplay(tx.Hash()),
		"state_independent": indep,
		"state_dependent":   dep,
		"network_fee":       netFeeVal,
	}
}

func verifyTxIndependent(tx *transaction.Transaction, cfg config.Blockchain) string {
	if tx.Size() > transaction.MaxTransactionSize {
		return "OverSize"
	}
	if len(tx.Script) == 0 || tx.Version != 0 || len(tx.Signers) == 0 || len(tx.Signers) != len(tx.Scripts) {
		return "Invalid"
	}
	if tx.SystemFee < 0 || tx.NetworkFee < 0 {
		return "Invalid"
	}
	if len(tx.Attributes) > transaction.MaxAttributes {
		return "InvalidAttribute"
	}
	if tx.SystemFee > cfg.MaxBlockSystemFee {
		return "Invalid"
	}
	// Check duplicate signers.
	seen := make(map[string]struct{}, len(tx.Signers))
	for _, s := range tx.Signers {
		k := string(s.Account.BytesBE())
		if _, dup := seen[k]; dup {
			return "Invalid"
		}
		seen[k] = struct{}{}
	}
	return "Succeed"
}

func calcTxNetworkFee(bc *core.Blockchain, cfg config.Blockchain, tx *transaction.Transaction) (int64, bool) {
	isHf := func(hf *config.Hardfork) bool {
		if hf == nil {
			return false
		}
		if h, ok := cfg.Hardforks[hf.String()]; ok {
			return h <= bc.BlockHeight()
		}
		return false
	}
	baseFee := bc.FeePerByte()
	execFeeFactor := int64(bc.GetBaseExecFee())
	netFee := int64(tx.Size()) * baseFee
	// Subtract witness byte sizes that fee.Calculate re-adds cleanly.
	sizeDelta := 0
	for i := range tx.Signers {
		w := &tx.Scripts[i]
		if len(w.VerificationScript) == 0 {
			// Contract-based witness: cannot determine statically without calling contract.
			return 0, false
		}
		if scparser.IsSignatureContract(w.VerificationScript) || scparser.IsMultiSigContract(w.VerificationScript) {
			vf, _ := fee.Calculate(execFeeFactor, w.VerificationScript, isHf)
			netFee += vf
			_ = sizeDelta
		} else {
			gas, err := bc.VerifyWitness(tx.Signers[i].Account, tx, w, 3_00000000)
			if err != nil {
				return 0, false
			}
			netFee += gas
		}
	}
	// Include attribute fees (e.g., NotaryAssisted).
	netFee += bc.CalculateAttributesFee(tx)
	_ = opcode.PUSH1
	_ = bytes.Equal
	_ = binary.LittleEndian
	_ = bigint.ToBytes
	return netFee, true
}

func mapTxErr(err error) string {
	switch {
	case err == nil:
		return "Succeed"
	case errors.Is(err, core.ErrTxExpired):
		return "Expired"
	case errors.Is(err, core.ErrTxNotYetValid):
		return "Invalid"
	case errors.Is(err, core.ErrInsufficientFunds):
		return "InsufficientFunds"
	case errors.Is(err, core.ErrTxSmallNetworkFee):
		return "InsufficientFunds"
	case errors.Is(err, core.ErrTxTooBig):
		return "OverSize"
	case errors.Is(err, core.ErrMemPoolConflict):
		return "HasConflicts"
	case errors.Is(err, core.ErrInvalidAttribute), errors.Is(err, transaction.ErrInvalidAttribute):
		return "InvalidAttribute"
	case errors.Is(err, core.ErrInvalidSignature), errors.Is(err, core.ErrWitnessHashMismatch),
		errors.Is(err, core.ErrVerificationFailed), errors.Is(err, core.ErrInvalidInvocationScript),
		errors.Is(err, core.ErrInvalidVerificationScript):
		return "InvalidSignature"
	case errors.Is(err, core.ErrPolicy):
		return "PolicyFail"
	default:
		return "Invalid"
	}
}

func handleVerifyHeader(req map[string]any) map[string]any {
	hf := getString(req, "hardfork", "huyao")
	hdrRaw, err := hex.DecodeString(getString(req, "header_hex", ""))
	if err != nil {
		return map[string]any{"deserialize_ok": false, "error": err.Error()}
	}
	cfg, _, err := buildConfig(hf)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	cfg.SkipBlockVerification = false

	hdr := &block.Header{StateRootEnabled: cfg.StateRootInHeader}
	br := gio.NewBinReaderFromBuf(hdrRaw)
	hdr.DecodeBinary(br)
	if br.Err != nil {
		return map[string]any{"deserialize_ok": false, "error": br.Err.Error()}
	}
	if br.Len() != 0 {
		return map[string]any{"deserialize_ok": false, "error": "trailing bytes in header"}
	}

	mem := storage.NewMemoryStore()
	bc, err := core.NewBlockchain(mem, cfg, nopLogger)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	// AddHeaders drops headers at or below the current tip and returns nil
	// for an empty batch. Keep the decode/hash result, but do not report a
	// successful verification for a header that was never checked.
	if hdr.Index <= bc.HeaderHeight() {
		return map[string]any{
			"deserialize_ok":       true,
			"hash":                 uint256ToDisplay(hdr.Hash()),
			"verification_skipped": "height_already_present",
		}
	}
	verifyOk := true
	if prevHex, ok := req["prev_header_hex"].(string); ok && prevHex != "" {
		prevRaw, perr := hex.DecodeString(prevHex)
		if perr != nil {
			return map[string]any{"harness_error": perr.Error()}
		}
		prev := &block.Header{StateRootEnabled: cfg.StateRootInHeader}
		pbr := gio.NewBinReaderFromBuf(prevRaw)
		prev.DecodeBinary(pbr)
		if pbr.Err != nil || pbr.Len() != 0 {
			verifyOk = false
		} else {
			if err := bc.AddHeaders(prev, hdr); err != nil {
				verifyOk = false
			}
		}
	} else {
		if err := bc.AddHeaders(hdr); err != nil {
			verifyOk = false
		}
	}
	return map[string]any{
		"deserialize_ok": true,
		"hash":           uint256ToDisplay(hdr.Hash()),
		"verify_ok":      verifyOk,
	}
}
