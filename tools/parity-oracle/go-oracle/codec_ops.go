package main

import (
	"encoding/hex"
	"fmt"
	"sort"

	"github.com/nspcc-dev/neo-go/pkg/core/block"
	"github.com/nspcc-dev/neo-go/pkg/core/transaction"
	gio "github.com/nspcc-dev/neo-go/pkg/io"
	"github.com/nspcc-dev/neo-go/pkg/network"
	"github.com/nspcc-dev/neo-go/pkg/network/payload"
	"github.com/nspcc-dev/neo-go/pkg/util"
	"github.com/pierrec/lz4"
)

func handleP2PDecode(req map[string]any) map[string]any {
	raw, err := hex.DecodeString(getString(req, "msg_hex", ""))
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	if len(raw) < 3 {
		return map[string]any{"ok": false, "error": "incomplete frame"}
	}
	flags := raw[0]
	cmd := network.CommandType(raw[1])
	// Decode outer varbytes payload first to match raw payload_hex contract.
	brRaw := gio.NewBinReaderFromBuf(raw[2:])
	wirePayload := brRaw.ReadVarBytes(payload.MaxSize)
	if brRaw.Err != nil {
		return map[string]any{"ok": false, "error": brRaw.Err.Error()}
	}
	if brRaw.Len() != 0 {
		return map[string]any{"ok": false, "error": "trailing bytes in frame"}
	}

	// Validate via real neo-go Message.Decode (checks flags, command, LZ4, max size).
	var msg network.Message
	br := gio.NewBinReaderFromBuf(raw)
	if err := msg.Decode(br); err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	if flags == byte(network.Compressed) {
		if len(wirePayload) < 4 {
			return map[string]any{"ok": false, "error": "compressed payload too short"}
		}
		origLen := uint32(wirePayload[0]) | uint32(wirePayload[1])<<8 | uint32(wirePayload[2])<<16 | uint32(wirePayload[3])<<24
		if int(origLen) > payload.MaxSize {
			return map[string]any{"ok": false, "error": "compressed payload exceeds max size"}
		}
		out := make([]byte, origLen)
		if _, uerr := lz4.UncompressBlock(wirePayload[4:], out); uerr != nil {
			return map[string]any{"ok": false, "error": uerr.Error()}
		}
	}

	payloadHex := ""
	switch cmd {
	case network.CMDVerack, network.CMDGetAddr, network.CMDMempool, network.CMDFilterClear, network.CMDAlert, network.CMDReject:
		payloadHex = ""
	default:
		if msg.Payload != nil {
			bw := gio.NewBufBinWriter()
			msg.Payload.EncodeBinary(bw.BinWriter)
			if bw.Err == nil {
				payloadHex = hex.EncodeToString(bw.Bytes())
			}
		}
	}
	return map[string]any{
		"ok":          true,
		"flags":       int(flags),
		"command":     int(cmd),
		"payload_hex": payloadHex,
	}
}

const (
	dbftChangeView      byte = 0x00
	dbftPrepareRequest  byte = 0x20
	dbftPrepareResponse byte = 0x21
	dbftCommit          byte = 0x30
	dbftRecoveryRequest byte = 0x40
	dbftRecoveryMessage byte = 0x41
)

func handleDbftDecode(req map[string]any) map[string]any {
	raw, err := hex.DecodeString(getString(req, "data_hex", ""))
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	validatorsCount := int(getInt64(req, "validators_count", 7))
	maxTx := uint32(getInt64(req, "max_transactions_per_block", 512))

	br := gio.NewBinReaderFromBuf(raw)
	msgType := br.ReadB()
	blockIndex := br.ReadU32LE()
	validatorIndex := br.ReadB()
	viewNumber := br.ReadB()
	if br.Err != nil {
		return map[string]any{"ok": false, "error": br.Err.Error()}
	}

	verify := int(validatorIndex) < validatorsCount
	bw := gio.NewBufBinWriter()
	bw.WriteB(msgType)
	bw.WriteU32LE(blockIndex)
	bw.WriteB(validatorIndex)
	bw.WriteB(viewNumber)

	var recoveryObj map[string]any
	switch msgType {
	case dbftChangeView:
		ts := br.ReadU64LE()
		reason := br.ReadB()
		if br.Err != nil || br.Len() != 0 {
			return map[string]any{"ok": false, "error": "invalid ChangeView payload"}
		}
		bw.WriteU64LE(ts)
		bw.WriteB(reason)
		// C# ChangeView.Verify checks reason is valid enum (0..=5).
		if reason > 5 {
			verify = false
		}
	case dbftPrepareRequest:
		version := br.ReadU32LE()
		var prevHash util.Uint256
		prevHash.DecodeBinary(br)
		ts := br.ReadU64LE()
		nonce := br.ReadU64LE()
		txCount := br.ReadVarUint()
		if br.Err != nil {
			return map[string]any{"ok": false, "error": br.Err.Error()}
		}
		if txCount > uint64(maxTx) {
			verify = false
		}
		hashes := make([]util.Uint256, 0, min(txCount, uint64(block.MaxTransactionsPerBlock)))
		seen := make(map[util.Uint256]struct{})
		for i := uint64(0); i < txCount; i++ {
			var h util.Uint256
			h.DecodeBinary(br)
			if br.Err != nil {
				return map[string]any{"ok": false, "error": br.Err.Error()}
			}
			if _, dup := seen[h]; dup {
				verify = false
			}
			seen[h] = struct{}{}
			hashes = append(hashes, h)
		}
		if br.Len() != 0 {
			return map[string]any{"ok": false, "error": "trailing bytes in PrepareRequest"}
		}
		bw.WriteU32LE(version)
		prevHash.EncodeBinary(bw.BinWriter)
		bw.WriteU64LE(ts)
		bw.WriteU64LE(nonce)
		bw.WriteVarUint(txCount)
		for _, h := range hashes {
			h.EncodeBinary(bw.BinWriter)
		}
	case dbftPrepareResponse:
		var prepHash util.Uint256
		prepHash.DecodeBinary(br)
		if br.Err != nil || br.Len() != 0 {
			return map[string]any{"ok": false, "error": "invalid PrepareResponse payload"}
		}
		prepHash.EncodeBinary(bw.BinWriter)
	case dbftCommit:
		sig := make([]byte, 64)
		br.ReadBytes(sig)
		if br.Err != nil || br.Len() != 0 {
			return map[string]any{"ok": false, "error": "invalid Commit payload"}
		}
		bw.WriteBytes(sig)
	case dbftRecoveryRequest:
		ts := br.ReadU64LE()
		if br.Err != nil || br.Len() != 0 {
			return map[string]any{"ok": false, "error": "invalid RecoveryRequest payload"}
		}
		bw.WriteU64LE(ts)
	case dbftRecoveryMessage:
		cvLen := int(br.ReadVarUint())
		if br.Err != nil || cvLen > validatorsCount {
			return map[string]any{"ok": false, "error": "invalid ChangeView array in RecoveryMessage"}
		}
		type cvCompact struct {
			idx    byte
			origV  byte
			ts     uint64
			invoc  []byte
		}
		cvs := make([]cvCompact, 0, cvLen)
		for i := 0; i < cvLen; i++ {
			idx := br.ReadB()
			origV := br.ReadB()
			ts := br.ReadU64LE()
			inv := br.ReadVarBytes(transaction.MaxInvocationScript)
			if br.Err != nil {
				return map[string]any{"ok": false, "error": br.Err.Error()}
			}
			cvs = append(cvs, cvCompact{idx: idx, origV: origV, ts: ts, invoc: inv})
		}
		hasPrepReq := br.ReadB() == 1
		if br.Err != nil {
			return map[string]any{"ok": false, "error": br.Err.Error()}
		}
		var prepReqHex any
		var prepReqRaw []byte
		var prepHashHex any
		var prepHashBytes []byte
		if hasPrepReq {
			start := len(raw) - br.Len()
			ver := br.ReadU32LE()
			var prevH util.Uint256
			prevH.DecodeBinary(br)
			ts := br.ReadU64LE()
			nonce := br.ReadU64LE()
			cnt := br.ReadVarUint()
			if br.Err != nil || cnt > uint64(maxTx) {
				return map[string]any{"ok": false, "error": "invalid embedded PrepareRequest"}
			}
			for i := uint64(0); i < cnt; i++ {
				var h util.Uint256
				h.DecodeBinary(br)
			}
			if br.Err != nil {
				return map[string]any{"ok": false, "error": br.Err.Error()}
			}
			_ = ver
			_ = ts
			_ = nonce
			end := len(raw) - br.Len()
			prepReqRaw = raw[start:end]
			full := make([]byte, 0, 7+len(prepReqRaw))
			full = append(full, dbftPrepareRequest)
			hdrBuf := make([]byte, 6)
			hdrBuf[0] = byte(blockIndex)
			hdrBuf[1] = byte(blockIndex >> 8)
			hdrBuf[2] = byte(blockIndex >> 16)
			hdrBuf[3] = byte(blockIndex >> 24)
			hdrBuf[4] = validatorIndex
			hdrBuf[5] = viewNumber
			full = append(full, hdrBuf...)
			full = append(full, prepReqRaw...)
			prepReqHex = hex.EncodeToString(full)
		} else {
			var ph util.Uint256
			ph.DecodeBinary(br)
			if br.Err != nil {
				return map[string]any{"ok": false, "error": br.Err.Error()}
			}
			prepHashBytes = ph.BytesBE()
			prepHashHex = hex.EncodeToString(prepHashBytes)
		}

		prepLen := int(br.ReadVarUint())
		if br.Err != nil || prepLen > validatorsCount {
			return map[string]any{"ok": false, "error": "invalid Preparation array in RecoveryMessage"}
		}
		type prepCompact struct {
			idx   byte
			invoc []byte
		}
		preps := make([]prepCompact, 0, prepLen)
		for i := 0; i < prepLen; i++ {
			idx := br.ReadB()
			inv := br.ReadVarBytes(transaction.MaxInvocationScript)
			if br.Err != nil {
				return map[string]any{"ok": false, "error": br.Err.Error()}
			}
			preps = append(preps, prepCompact{idx: idx, invoc: inv})
		}

		commitLen := int(br.ReadVarUint())
		if br.Err != nil || commitLen > validatorsCount {
			return map[string]any{"ok": false, "error": "invalid Commit array in RecoveryMessage"}
		}
		type commitCompact struct {
			view  byte
			idx   byte
			sig   []byte
			invoc []byte
		}
		commits := make([]commitCompact, 0, commitLen)
		for i := 0; i < commitLen; i++ {
			v := br.ReadB()
			idx := br.ReadB()
			sig := make([]byte, 64)
			br.ReadBytes(sig)
			inv := br.ReadVarBytes(transaction.MaxInvocationScript)
			if br.Err != nil {
				return map[string]any{"ok": false, "error": br.Err.Error()}
			}
			commits = append(commits, commitCompact{view: v, idx: idx, sig: sig, invoc: inv})
		}
		if br.Len() != 0 {
			return map[string]any{"ok": false, "error": "trailing bytes in RecoveryMessage"}
		}

		bw.WriteVarUint(uint64(len(cvs)))
		for _, c := range cvs {
			bw.WriteB(c.idx)
			bw.WriteB(c.origV)
			bw.WriteU64LE(c.ts)
			bw.WriteVarBytes(c.invoc)
		}
		if hasPrepReq {
			bw.WriteB(1)
			bw.WriteBytes(prepReqRaw)
		} else {
			bw.WriteB(0)
			bw.WriteBytes(prepHashBytes)
		}
		bw.WriteVarUint(uint64(len(preps)))
		for _, p := range preps {
			bw.WriteB(p.idx)
			bw.WriteVarBytes(p.invoc)
		}
		bw.WriteVarUint(uint64(len(commits)))
		for _, cm := range commits {
			bw.WriteB(cm.view)
			bw.WriteB(cm.idx)
			bw.WriteBytes(cm.sig)
			bw.WriteVarBytes(cm.invoc)
		}

		sort.Slice(cvs, func(i, j int) bool { return cvs[i].idx < cvs[j].idx })
		sort.Slice(preps, func(i, j int) bool { return preps[i].idx < preps[j].idx })
		sort.Slice(commits, func(i, j int) bool { return commits[i].idx < commits[j].idx })

		cvOut := make([]any, 0, len(cvs))
		for _, c := range cvs {
			cvOut = append(cvOut, map[string]any{
				"validator_index":       int(c.idx),
				"original_view_number":  int(c.origV),
				"timestamp":             c.ts,
				"invocation_script_hex": hex.EncodeToString(c.invoc),
			})
		}
		prepOut := make([]any, 0, len(preps))
		for _, p := range preps {
			prepOut = append(prepOut, map[string]any{
				"validator_index":       int(p.idx),
				"invocation_script_hex": hex.EncodeToString(p.invoc),
			})
		}
		commitOut := make([]any, 0, len(commits))
		for _, cm := range commits {
			commitOut = append(commitOut, map[string]any{
				"view_number":           int(cm.view),
				"validator_index":       int(cm.idx),
				"signature_hex":         hex.EncodeToString(cm.sig),
				"invocation_script_hex": hex.EncodeToString(cm.invoc),
			})
		}
		recoveryObj = map[string]any{
			"change_view_messages":  cvOut,
			"prepare_request_hex":   prepReqHex,
			"preparation_hash_hex":  prepHashHex,
			"preparation_messages":  prepOut,
			"commit_messages":       commitOut,
		}
	default:
		return map[string]any{"ok": false, "error": fmt.Sprintf("unknown consensus message type: 0x%02x", msgType)}
	}

	out := map[string]any{
		"ok":              true,
		"type":            int(msgType),
		"block_index":     blockIndex,
		"validator_index": int(validatorIndex),
		"view_number":     int(viewNumber),
		"verify":          verify,
		"canonical_hex":   hex.EncodeToString(bw.Bytes()),
	}
	if recoveryObj != nil {
		out["recovery"] = recoveryObj
	}
	return out
}
