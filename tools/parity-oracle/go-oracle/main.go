package main

import (
	"bufio"
	"crypto/elliptic"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"os"
	"sort"
	"strings"
	"time"

	"github.com/nspcc-dev/neo-go/pkg/config"
	"github.com/nspcc-dev/neo-go/pkg/config/netmode"
	"github.com/nspcc-dev/neo-go/pkg/core"
	"github.com/nspcc-dev/neo-go/pkg/core/block"
	"github.com/nspcc-dev/neo-go/pkg/core/interop/interopnames"
	"github.com/nspcc-dev/neo-go/pkg/core/mpt"
	"github.com/nspcc-dev/neo-go/pkg/core/native/nativenames"
	"github.com/nspcc-dev/neo-go/pkg/core/storage"
	"github.com/nspcc-dev/neo-go/pkg/core/transaction"
	"github.com/nspcc-dev/neo-go/pkg/crypto/hash"
	"github.com/nspcc-dev/neo-go/pkg/crypto/keys"
	"github.com/nspcc-dev/neo-go/pkg/encoding/address"
	"github.com/nspcc-dev/neo-go/pkg/encoding/fixedn"
	gio "github.com/nspcc-dev/neo-go/pkg/io"
	"github.com/nspcc-dev/neo-go/pkg/smartcontract"
	"github.com/nspcc-dev/neo-go/pkg/smartcontract/callflag"
	"github.com/nspcc-dev/neo-go/pkg/smartcontract/manifest"
	"github.com/nspcc-dev/neo-go/pkg/smartcontract/trigger"
	"github.com/nspcc-dev/neo-go/pkg/util"
	"github.com/nspcc-dev/neo-go/pkg/vm/emit"
	"github.com/nspcc-dev/neo-go/pkg/vm/opcode"
	"github.com/nspcc-dev/neo-go/pkg/vm/stackitem"
	"github.com/nspcc-dev/neo-go/pkg/vm/vmstate"
	"go.uber.org/zap"
)

const (
	defaultTimestampMs uint64 = 1_700_000_000_000
	defaultGasLimit    int64  = 20_000_000_000
)

var mainnetCommitteeHex = []string{
	"03b209fd4f53a7170ea4444e0cb0a6bb6a53c2bd016926989cf85f9b0fba17a70c",
	"02df48f60e8f3e01c48ff40b9b7f1310d7a8b2a193188befe1c2e3df740e895093",
	"03b8d9d5771d8f513aa0869b9cc8d50986403b78c6da36890638c3d46a5adce04a",
	"02ca0e27697b9c248f6f16e085fd0061e26f44da85b58ee835c110caa5ec3ba554",
	"024c7b7fb6c310fccf1ba33b082519d82964ea93868d676662d4a59ad548df0e7d",
	"02aaec38470f6aad0042c6e877cfd8087d2676b0f516fddd362801b9bd3936399e",
	"02486fd15702c4490a26703112a5cc1d0923fd697a33406bd5a1c00e0013b09a70",
}

var (
	onPersistScript  []byte
	postPersistScript []byte
	nopLogger        = zap.NewNop()
)

func init() {
	address.Prefix = 0x35
	w1 := gio.NewBufBinWriter()
	emit.Syscall(w1.BinWriter, interopnames.SystemContractNativeOnPersist)
	onPersistScript = w1.Bytes()

	w2 := gio.NewBufBinWriter()
	emit.Syscall(w2.BinWriter, interopnames.SystemContractNativePostPersist)
	postPersistScript = w2.Bytes()
}

func main() {
	reader := bufio.NewReaderSize(os.Stdin, 64*1024*1024)
	writer := bufio.NewWriterSize(os.Stdout, 1024*1024)

	for {
		line, err := reader.ReadBytes('\n')
		if err != nil && len(line) == 0 {
			if err == io.EOF {
				return
			}
			return
		}
		trimmed := strings.TrimSpace(strings.TrimPrefix(string(line), "\ufeff"))
		if trimmed == "" {
			if err == io.EOF {
				return
			}
			continue
		}
		var req map[string]any
		var resp map[string]any
		if jerr := json.Unmarshal([]byte(trimmed), &req); jerr != nil {
			resp = map[string]any{"harness_error": fmt.Sprintf("JSON parse error: %v", jerr)}
		} else {
			resp = handleRequestSafe(req)
		}
		encoded, jerr := json.Marshal(resp)
		if jerr != nil {
			encoded = []byte(`{"harness_error":"marshal error"}`)
		}
		_, _ = writer.WriteString("@PARITY@")
		_, _ = writer.Write(encoded)
		_ = writer.WriteByte('\n')
		if ferr := writer.Flush(); ferr != nil {
			return
		}
		if err == io.EOF {
			return
		}
	}
}

func handleRequestSafe(req map[string]any) (resp map[string]any) {
	defer func() {
		if r := recover(); r != nil {
			resp = map[string]any{"harness_error": fmt.Sprintf("panic: %v", r)}
		}
	}()
	op, _ := req["op"].(string)
	switch op {
	case "capabilities":
		return handleCapabilities()
	case "native_surface":
		return handleNativeSurface(req)
	case "exec_script":
		return handleExecScript(req)
	case "exec_trace":
		return handleExecTrace(req)
	case "exec_block":
		return handleExecBlock(req)
	case "exec_blocks":
		return handleExecBlocks(req)
	case "parse_manifest":
		return handleParseManifest(req)
	case "verify_signer":
		return handleVerifySigner(req)
	case "verify_tx":
		return handleVerifyTx(req)
	case "verify_header":
		return handleVerifyHeader(req)
	case "p2p_decode":
		return handleP2PDecode(req)
	case "dbft_decode":
		return handleDbftDecode(req)
	case "consensus_fsm":
		return handleConsensusFsm(req)
	case "mempool_sim":
		return handleMempoolSim(req)
	case "oracle_filter":
		return handleOracleFilter(req)
	case "oracle_policy":
		return handleOraclePolicy(req)
	case "rpc_batch":
		return handleRpcBatch(req, false, false)
	case "state_rpc_batch":
		return handleRpcBatch(req, true, false)
	case "plugins_rpc_batch":
		return handleRpcBatch(req, false, true)
	default:
		return map[string]any{"harness_error": fmt.Sprintf("unsupported op in go-oracle: %s", op)}
	}
}

func buildConfig(hardfork string) (config.Blockchain, bool, error) {
	allConfigForks := []config.Hardfork{
		config.HFAspidochelone,
		config.HFBasilisk,
		config.HFCockatrice,
		config.HFDomovoi,
		config.HFEchidna,
		config.HFFaun,
		config.HFGorgon,
		config.HFHuyao,
	}
	maxIdx := -2
	activateIara := false
	switch hardfork {
	case "pre_aspidochelone":
		maxIdx = -1
	case "aspidochelone":
		maxIdx = 0
	case "basilisk":
		maxIdx = 1
	case "cockatrice":
		maxIdx = 2
	case "domovoi":
		maxIdx = 3
	case "echidna":
		maxIdx = 4
	case "faun":
		maxIdx = 5
	case "gorgon":
		maxIdx = 6
	case "huyao":
		maxIdx = 7
	case "iara":
		maxIdx = 7
		activateIara = true
	default:
		return config.Blockchain{}, false, fmt.Errorf("unknown hardfork preset: %s", hardfork)
	}

	hfs := make(map[string]uint32, len(allConfigForks))
	for i, hf := range allConfigForks {
		if i <= maxIdx {
			hfs[hf.String()] = 0
		} else {
			hfs[hf.String()] = ^uint32(0)
		}
	}

	cfg := config.Blockchain{
		ProtocolConfiguration: config.ProtocolConfiguration{
			Magic:                       netmode.Magic(860833102),
			MemPoolSize:                 50000,
			Hardforks:                   hfs,
			InitialGASSupply:            fixedn.Fixed8(52_000_000_00000000),
			MaxBlockSize:                262144,
			MaxBlockSystemFee:           9000_00000000,
			MaxTraceableBlocks:          2102400,
			MaxTransactionsPerBlock:     512,
			MaxValidUntilBlockIncrement: 5760,
			StandbyCommittee:            mainnetCommitteeHex,
			TimePerBlock:                15 * time.Second,
			ValidatorsCount:             7,
			VerifyTransactions:          false,
		},
	}
	return cfg, activateIara, nil
}

func buildConfigFromReq(req map[string]any) (config.Blockchain, bool, error) {
	hf := getString(req, "hardfork", "huyao")
	cfg, activateIara, err := buildConfig(hf)
	if err != nil {
		return cfg, false, err
	}
	if sched, ok := req["hardfork_schedule"].(map[string]any); ok {
		allConfigForks := []config.Hardfork{
			config.HFAspidochelone,
			config.HFBasilisk,
			config.HFCockatrice,
			config.HFDomovoi,
			config.HFEchidna,
			config.HFFaun,
			config.HFGorgon,
			config.HFHuyao,
		}
		hfs := make(map[string]uint32, len(allConfigForks))
		for _, f := range allConfigForks {
			hfs[f.String()] = ^uint32(0)
		}
		for name, rawVal := range sched {
			var hfEnum config.Hardfork
			switch name {
			case "aspidochelone":
				hfEnum = config.HFAspidochelone
			case "basilisk":
				hfEnum = config.HFBasilisk
			case "cockatrice":
				hfEnum = config.HFCockatrice
			case "domovoi":
				hfEnum = config.HFDomovoi
			case "echidna":
				hfEnum = config.HFEchidna
			case "faun":
				hfEnum = config.HFFaun
			case "gorgon":
				hfEnum = config.HFGorgon
			case "huyao":
				hfEnum = config.HFHuyao
			default:
				return cfg, false, fmt.Errorf("unknown hardfork in hardfork_schedule: %s", name)
			}
			fVal, ok := rawVal.(float64)
			if !ok || fVal < 0 || fVal > float64(^uint32(0)) {
				return cfg, false, fmt.Errorf("invalid activation height for %s: %v", name, rawVal)
			}
			hfs[hfEnum.String()] = uint32(fVal)
		}
		cfg.Hardforks = hfs
		activateIara = false
	}
	return cfg, activateIara, nil
}

func newChainFromReq(req map[string]any) (*core.Blockchain, *storage.MemoryStore, config.Blockchain, bool, error) {
	cfg, activateIara, err := buildConfigFromReq(req)
	if err != nil {
		return nil, nil, cfg, false, err
	}
	mem := storage.NewMemoryStore()
	bc, err := core.NewBlockchain(mem, cfg, nopLogger)
	if err != nil {
		return nil, nil, cfg, false, err
	}
	if activateIara {
		b1 := buildPersistingBlock(cfg, bc.GetHeaderHash(0), 1, defaultTimestampMs)
		if err := persistEmptyWithIara(bc, mem, b1, cfg); err != nil {
			return nil, nil, cfg, false, err
		}
	}
	return bc, mem, cfg, activateIara, nil
}

func newChain(hardfork string) (*core.Blockchain, *storage.MemoryStore, config.Blockchain, bool, error) {
	cfg, activateIara, err := buildConfig(hardfork)
	if err != nil {
		return nil, nil, cfg, false, err
	}
	mem := storage.NewMemoryStore()
	bc, err := core.NewBlockchain(mem, cfg, nopLogger)
	if err != nil {
		return nil, nil, cfg, false, err
	}
	if activateIara {
		b1 := buildPersistingBlock(cfg, bc.GetHeaderHash(0), 1, defaultTimestampMs)
		if err := persistEmptyWithIara(bc, mem, b1, cfg); err != nil {
			return nil, nil, cfg, false, err
		}
	}
	return bc, mem, cfg, activateIara, nil
}

func standbyBFTAddress(cfg config.Blockchain) util.Uint160 {
	pubs := make(keys.PublicKeys, 0, cfg.ValidatorsCount)
	for i := 0; i < int(cfg.ValidatorsCount); i++ {
		raw, _ := hex.DecodeString(cfg.StandbyCommittee[i])
		pub, _ := keys.NewPublicKeyFromBytes(raw, elliptic.P256())
		pubs = append(pubs, pub)
	}
	m := smartcontract.GetDefaultHonestNodeCount(len(pubs))
	script, _ := smartcontract.CreateMultiSigRedeemScript(m, pubs)
	return util.Uint160(hash160(script))
}

func hash160(b []byte) []byte {
	h := hash.Hash160(b)
	return h.BytesBE()
}

func buildPersistingBlock(cfg config.Blockchain, prevHash util.Uint256, index uint32, ts uint64) *block.Block {
	b := block.New(cfg.StateRootInHeader)
	b.Header = block.Header{
		Version:       0,
		PrevHash:      prevHash,
		MerkleRoot:    util.Uint256{},
		Timestamp:     ts,
		Nonce:         0,
		Index:         index,
		PrimaryIndex:  0,
		NextConsensus: standbyBFTAddress(cfg),
		Script: transaction.Witness{
			InvocationScript:   []byte{},
			VerificationScript: []byte{byte(opcode.PUSH1)},
		},
	}
	return b
}

func persistEmptyWithIara(bc *core.Blockchain, _ *storage.MemoryStore, b *block.Block, _ config.Blockchain) error {
	ic0, err := bc.GetTestVM(trigger.OnPersist, nil, b)
	if err != nil {
		return err
	}
	d := ic0.DAO.GetPrivate()
	ic0.DAO = d
	ic0.VM.LoadScriptWithFlags(onPersistScript, callflag.All)
	if err := ic0.Exec(); err != nil {
		return err
	}
	// Activate Iara via PolicyContract (-7) prefix 25 ("Iara" -> height 1) before block 1.
	seedStore := d.Store
	_ = seedStore.PutChangeSet(nil, map[string][]byte{
		string(makeStorageKey(-7, append([]byte{25}, []byte("Iara")...))): {1, 0, 0, 0},
	})
	ic2, err := bc.GetTestVM(trigger.PostPersist, nil, b)
	if err != nil {
		return err
	}
	ic2.DAO = d
	ic2.VM.LoadScriptWithFlags(postPersistScript, callflag.All)
	if err := ic2.Exec(); err != nil {
		return err
	}
	_, err = d.Persist()
	return err
}

func uint160ToDisplay(h util.Uint160) string {
	return "0x" + h.StringLE()
}

func uint256ToDisplay(h util.Uint256) string {
	return "0x" + h.StringLE()
}

func handleNativeSurface(req map[string]any) map[string]any {
	hf := getString(req, "hardfork", "huyao")
	bc, _, _, _, err := newChain(hf)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	contracts := make([]map[string]any, 0, len(nativenames.All))
	for _, name := range nativenames.All {
		h, err := bc.GetContractScriptHash(0)
		_ = h
		_ = err
		_ = name
	}
	// Enumerate native contracts by negative IDs until missing (-1, -2, ...).
	type contractRow struct {
		id  int32
		row map[string]any
	}
	rows := make([]contractRow, 0, 16)
	for id := int32(-1); id >= -20; id-- {
		ch, err := bc.GetContractScriptHash(id)
		if err != nil {
			continue
		}
		cs := bc.GetContractState(ch)
		if cs == nil {
			continue
		}
		si, err := cs.ToStackItem()
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
		raw, err := stackitem.Serialize(si)
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
		rows = append(rows, contractRow{
			id: id,
			row: map[string]any{
				"id":             cs.ID,
				"name":           cs.Manifest.Name,
				"hash":           uint160ToDisplay(cs.Hash),
				"update_counter": cs.UpdateCounter,
				"nef_script_hex": hex.EncodeToString(cs.NEF.Script),
				"nef_checksum":   cs.NEF.Checksum,
				"stack_item_hex": hex.EncodeToString(raw),
			},
		})
	}
	sort.Slice(rows, func(i, j int) bool { return rows[i].id < rows[j].id })
	for _, r := range rows {
		contracts = append(contracts, r.row)
	}

	type kvRow struct {
		id  int32
		key string
		val string
	}
	kvs := make([]kvRow, 0, 64)
	if ic, err := bc.GetTestVM(trigger.Application, nil, nil); err == nil {
		for _, r := range rows {
			id := r.id
			ic.DAO.Seek(id, storage.SeekRange{}, func(k, v []byte) bool {
				kvs = append(kvs, kvRow{
					id:  id,
					key: hex.EncodeToString(k),
					val: hex.EncodeToString(v),
				})
				return true
			})
		}
	}
	sort.Slice(kvs, func(i, j int) bool {
		if kvs[i].id != kvs[j].id {
			return kvs[i].id < kvs[j].id
		}
		return kvs[i].key < kvs[j].key
	})
	entries := make([]map[string]any, 0, len(kvs))
	for _, e := range kvs {
		entries = append(entries, map[string]any{
			"id":        e.id,
			"key_hex":   e.key,
			"value_hex": e.val,
		})
	}
	return map[string]any{
		"contracts": contracts,
		"storage":   entries,
	}
}

func makeStorageKey(id int32, key []byte) []byte {
	buf := make([]byte, 5+len(key))
	buf[0] = byte(storage.STStorage)
	binary.LittleEndian.PutUint32(buf[1:5], uint32(id))
	copy(buf[5:], key)
	return buf
}

func seedStorage(st storage.Store, req map[string]any) error {
	preRaw, ok := req["pre_storage"].([]any)
	if !ok {
		return nil
	}
	stores := make(map[string][]byte, len(preRaw))
	for _, item := range preRaw {
		m, ok := item.(map[string]any)
		if !ok {
			continue
		}
		id := int32(getInt64(m, "id", 0))
		k, err := hex.DecodeString(getString(m, "key_hex", ""))
		if err != nil {
			return err
		}
		v, err := hex.DecodeString(getString(m, "value_hex", ""))
		if err != nil {
			return err
		}
		stores[string(makeStorageKey(id, k))] = v
	}
	if len(stores) > 0 {
		return st.PutChangeSet(nil, stores)
	}
	return nil
}

func buildContainerTx(req map[string]any, blockIndex uint32) (*transaction.Transaction, error) {
	signers := make([]transaction.Signer, 0)
	if sRaw, ok := req["signers"].([]any); ok {
		for _, item := range sRaw {
			m, ok := item.(map[string]any)
			if !ok {
				continue
			}
			acctBytes, err := hex.DecodeString(getString(m, "account", ""))
			if err != nil {
				return nil, err
			}
			acct, err := util.Uint160DecodeBytesBE(reverseBytes(acctBytes))
			if err != nil {
				return nil, err
			}
			scope := transaction.WitnessScope(getInt64(m, "scopes", int64(transaction.CalledByEntry)))
			var allowedContracts []util.Uint160
			if acRaw, ok := m["allowed_contracts"].([]any); ok {
				for _, x := range acRaw {
					b, err := hex.DecodeString(x.(string))
					if err != nil {
						return nil, err
					}
					u, err := util.Uint160DecodeBytesLE(b)
					if err != nil {
						return nil, err
					}
					allowedContracts = append(allowedContracts, u)
				}
			}
			var allowedGroups []*keys.PublicKey
			if agRaw, ok := m["allowed_groups"].([]any); ok {
				for _, x := range agRaw {
					b, err := hex.DecodeString(x.(string))
					if err != nil {
						return nil, err
					}
					pk, err := keys.NewPublicKeyFromBytes(b, elliptic.P256())
					if err != nil {
						return nil, err
					}
					allowedGroups = append(allowedGroups, pk)
				}
			}
			var rules []transaction.WitnessRule
			if rRaw, ok := m["rules_hex"].([]any); ok {
				for _, x := range rRaw {
					b, err := hex.DecodeString(x.(string))
					if err != nil {
						return nil, err
					}
					var rule transaction.WitnessRule
					br := gio.NewBinReaderFromBuf(b)
					rule.DecodeBinary(br)
					if br.Err != nil {
						return nil, br.Err
					}
					rules = append(rules, rule)
				}
			}
			signers = append(signers, transaction.Signer{
				Account:          acct,
				Scopes:           scope,
				AllowedContracts: allowedContracts,
				AllowedGroups:    allowedGroups,
				Rules:            rules,
			})
		}
	}
	scripts := make([]transaction.Witness, len(signers))
	tx := &transaction.Transaction{
		Version:         0,
		Nonce:           0,
		SystemFee:       0,
		NetworkFee:      0,
		ValidUntilBlock: blockIndex + 100,
		Signers:         signers,
		Attributes:      []transaction.Attribute{},
		Script:          []byte{byte(opcode.RET)},
		Scripts:         scripts,
	}
	return tx, nil
}

func reverseBytes(in []byte) []byte {
	out := make([]byte, len(in))
	for i := range in {
		out[len(in)-1-i] = in[i]
	}
	return out
}

func handleExecScript(req map[string]any) map[string]any {
	return handleExecScriptInner(req, false)
}

func handleExecTrace(req map[string]any) map[string]any {
	return handleExecScriptInner(req, true)
}

func handleExecScriptInner(req map[string]any, trace bool) map[string]any {
	scriptHex := getString(req, "script_hex", "")
	scriptBytes, err := hex.DecodeString(scriptHex)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	gasLimit := getInt64(req, "gas_limit", defaultGasLimit)
	blockIndex := uint32(getInt64(req, "block_index", 1))
	ts := uint64(getInt64(req, "timestamp", int64(defaultTimestampMs)))
	withContainer := getBool(req, "with_container", true)
	maxSteps := int(getInt64(req, "max_steps", 512))
	if maxSteps < 1 {
		maxSteps = 1
	} else if maxSteps > 4096 {
		maxSteps = 4096
	}

	bc, _, cfg, _, err := newChainFromReq(req)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	var tx *transaction.Transaction
	if withContainer {
		tx, err = buildContainerTx(req, blockIndex)
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
	}
	b := buildPersistingBlock(cfg, bc.GetHeaderHash(0), blockIndex, ts)

	// Fork a private DAO from `bc.dao` so native caches and StoragePrefix are preserved.
	ic, err := bc.GetTestVM(trigger.Application, tx, b)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	seedDAO := ic.DAO.GetPrivate()
	if err := seedStorage(seedDAO.Store, req); err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	// Reload native caches after any pre_storage mutation? Wait: seedStorage writes raw storage.
	execDAO := seedDAO.GetPrivate()
	ic.DAO = execDAO
	ic.VM.SetGasLimit(gasLimit)
	ic.VM.LoadScriptWithFlags(scriptBytes, callflag.All)
	var execErr error
	traceSteps := make([]any, 0)
	traceTruncated := false
	if trace {
		for stepIdx := 0; stepIdx < maxSteps; stepIdx++ {
			if ic.VM.HasHalted() || ic.VM.HasFailed() {
				break
			}
			ctx := ic.VM.Context()
			if ctx == nil || len(ic.VM.Istack()) == 0 {
				break
			}
			ip, op := ctx.NextInstr()
			callDepth := len(ic.VM.Istack())
			gasBefore := ic.VM.GasConsumed()
			stepErr := ic.VM.Step()
			gasAfter := ic.VM.GasConsumed()
			stAfter := "NONE"
			estackDepth := 0
			var topItem any
			if stepErr != nil || ic.VM.HasFailed() {
				stAfter = "FAULT"
				execErr = stepErr
			} else if ic.VM.HasHalted() {
				stAfter = "HALT"
				estackDepth = ic.VM.Estack().Len()
				if estackDepth > 0 {
					topItem = encodeTraceItem(ic.VM.Estack().Top().Item(), 2)
				}
			} else {
				if c := ic.VM.Context(); c != nil {
					estackDepth = c.Estack().Len()
					if estackDepth > 0 {
						topItem = encodeTraceItem(c.Estack().Top().Item(), 2)
					}
				}
			}
			traceSteps = append(traceSteps, map[string]any{
				"step":         stepIdx,
				"ip":           ip,
				"opcode":       int(op),
				"call_depth":   callDepth,
				"gas_before":   gasBefore,
				"gas_after":    gasAfter,
				"estack_depth": estackDepth,
				"top_item":     topItem,
				"state_after":  stAfter,
			})
			if stepErr != nil || ic.VM.HasFailed() {
				break
			}
		}
		if !ic.VM.HasHalted() && !ic.VM.HasFailed() {
			traceTruncated = true
			execErr = ic.Exec()
		}
	} else {
		execErr = ic.Exec()
	}

	stateStr := "NONE"
	if ic.VM.HasHalted() {
		stateStr = "HALT"
	} else if ic.VM.HasFailed() {
		stateStr = "FAULT"
	} else if ic.VM.State() == vmstate.Break {
		stateStr = "BREAK"
	}

	stackOut := make([]any, 0)
	if stateStr == "HALT" {
		// In neo-go, Estack().ToArray() already iterates top-to-bottom (matching C# ResultStack).
		items := ic.VM.Estack().ToArray()
		for _, item := range items {
			stackOut = append(stackOut, encodeStackItem(item))
		}
	}

	notifOut := make([]any, 0)
	if stateStr == "HALT" {
		for _, n := range ic.Notifications {
			args := make([]any, 0, len(n.Item.Value().([]stackitem.Item)))
			for _, a := range n.Item.Value().([]stackitem.Item) {
				args = append(args, encodeStackItem(a))
			}
			notifOut = append(notifOut, map[string]any{
				"hash":       uint160ToDisplay(n.ScriptHash),
				"event_name": n.Name,
				"state":      args,
			})
		}
	}

	diffOut := make([]any, 0)
	if stateStr == "HALT" {
		diffOut = collectStorageDiff(execDAO.Store, execDAO.Version.StoragePrefix)
	}

	var faultVal any
	if stateStr == "FAULT" && execErr != nil {
		faultVal = execErr.Error()
	}

	gasLeft := int64(0)
	if gl := ic.VM.GasLeft(); gl != nil && gl.IsInt64() {
		gasLeft = gl.Int64()
	}

	out := map[string]any{
		"vm_state":      stateStr,
		"fee_consumed":  ic.VM.GasConsumed(),
		"gas_left":      gasLeft,
		"fault":         faultVal,
		"result_stack":  stackOut,
		"notifications": notifOut,
		"storage_diff":  diffOut,
	}
	if trace {
		out["truncated"] = traceTruncated
		out["steps"] = traceSteps
	}
	return out
}

func collectStorageDiff(cache *storage.MemCachedStore, prefix storage.KeyPrefix) []any {
	batch := cache.GetBatch()
	type diffRow struct {
		id    int32
		key   string
		state string
		val   string
	}
	rows := make([]diffRow, 0, len(batch.Put)+len(batch.Deleted))
	for _, p := range batch.Put {
		if len(p.Key) < 5 || p.Key[0] != byte(prefix) {
			continue
		}
		st := "Added"
		if p.Exists {
			st = "Changed"
		}
		rows = append(rows, diffRow{
			id:    int32(binary.LittleEndian.Uint32(p.Key[1:5])),
			key:   hex.EncodeToString(p.Key[5:]),
			state: st,
			val:   hex.EncodeToString(p.Value),
		})
	}
	for _, d := range batch.Deleted {
		if len(d.Key) < 5 || d.Key[0] != byte(prefix) || !d.Exists {
			continue
		}
		rows = append(rows, diffRow{
			id:    int32(binary.LittleEndian.Uint32(d.Key[1:5])),
			key:   hex.EncodeToString(d.Key[5:]),
			state: "Deleted",
			val:   "",
		})
	}
	sort.Slice(rows, func(i, j int) bool {
		if rows[i].id != rows[j].id {
			return rows[i].id < rows[j].id
		}
		return rows[i].key < rows[j].key
	})
	out := make([]any, 0, len(rows))
	for _, r := range rows {
		out = append(out, map[string]any{
			"id":        r.id,
			"key_hex":   r.key,
			"state":     r.state,
			"value_hex": r.val,
		})
	}
	return out
}

func handleExecBlock(req map[string]any) map[string]any {
	return execBlocksInternal(req, true)
}

func handleExecBlocks(req map[string]any) map[string]any {
	return execBlocksInternal(req, false)
}

func execBlocksInternal(req map[string]any, single bool) map[string]any {
	mode := getString(req, "mode", "single")
	withMpt := getBool(req, "include_mpt", getBool(req, "with_mpt", true))
	includeTxResults := getBool(req, "include_tx_results", mode != "batch")

	// exec_block uses the base timestamp. The first block in exec_blocks
	// starts one interval later, even in "single" execution mode.
	blockTimestamp := func(spec map[string]any, i int) uint64 {
		ts := defaultTimestampMs
		if !single {
			ts += uint64(i+1) * 15_000
		}
		return uint64(getInt64(spec, "timestamp", int64(ts)))
	}

	var blockSpecs []map[string]any
	if !single {
		raw, _ := req["blocks"].([]any)
		for _, x := range raw {
			if m, ok := x.(map[string]any); ok {
				blockSpecs = append(blockSpecs, m)
			}
		}
	}

	_, hasSeedStorage := req["seed_storage"]
	_, hasSeedBalances := req["seed_balances"]
	_, hasSeedBlocks := req["seed_blocks"]
	if !single && !hasSeedStorage && !hasSeedBalances && !hasSeedBlocks {
		cfg, activateIara, err := buildConfigFromReq(req)
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
		if !activateIara {
			cfg.SkipBlockVerification = true
			cfg.VerifyTransactions = false
			cfg.StateRootInHeader = false
			cfg.KeepOnlyLatestState = false

			mem := storage.NewMemoryStore()
			bc, err := core.NewBlockchain(mem, cfg, nopLogger)
			if err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			go bc.Run()
			defer bc.Close()

			zeroRoot := strings.Repeat("00", 32)
			rootHex := func(h uint32) string {
				if !withMpt {
					return zeroRoot
				}
				if sr, srErr := bc.GetStateRoot(h); srErr == nil && sr != nil {
					return hex.EncodeToString(sr.Root.BytesBE())
				}
				return zeroRoot
			}

			prevHash := bc.GetHeaderHash(0)
			perBlock := make([]any, 0, len(blockSpecs)+1)
			perBlock = append(perBlock, map[string]any{
				"index":      0,
				"hash":       uint256ToDisplay(prevHash),
				"state_root": rootHex(0),
			})
			for i, spec := range blockSpecs {
				idx := uint32(getInt64(spec, "block_index", int64(i+1)))
				ts := blockTimestamp(spec, i)
				primaryIdx := byte(getInt64(spec, "primary_index", 0))
				b := buildPersistingBlock(cfg, prevHash, idx, ts)
				b.PrimaryIndex = primaryIdx

				txField := "txs"
				if _, ok := spec["txs"]; !ok {
					if _, ok2 := spec["txs_hex"]; ok2 {
						txField = "txs_hex"
					}
				}
				if txHexes, ok := spec[txField].([]any); ok {
					txHashes := make([]util.Uint256, 0, len(txHexes))
					for _, x := range txHexes {
						raw, err := hex.DecodeString(x.(string))
						if err != nil {
							return map[string]any{"harness_error": err.Error()}
						}
						tx := &transaction.Transaction{}
						br := gio.NewBinReaderFromBuf(raw)
						tx.DecodeBinary(br)
						if br.Err != nil {
							return map[string]any{"harness_error": br.Err.Error()}
						}
						b.Transactions = append(b.Transactions, tx)
						txHashes = append(txHashes, tx.Hash())
					}
					if len(txHashes) > 0 {
						b.MerkleRoot = hash.CalcMerkleRoot(txHashes)
					}
				}
				if err := bc.AddBlock(b); err != nil {
					return map[string]any{"harness_error": err.Error()}
				}
				prevHash = b.Hash()
				blkObj := map[string]any{
					"index":      int(idx),
					"hash":       uint256ToDisplay(prevHash),
					"state_root": rootHex(idx),
				}
				if includeTxResults {
					blockTxResults := make([]any, 0, len(b.Transactions))
					for _, tx := range b.Transactions {
						aers, aerErr := bc.GetAppExecResults(tx.Hash(), trigger.Application)
						if aerErr != nil || len(aers) == 0 {
							return map[string]any{"harness_error": fmt.Sprintf("GetAppExecResults(%s): %v", tx.Hash().StringLE(), aerErr)}
						}
						aer := aers[0]
						stateStr := "FAULT"
						if aer.VMState == vmstate.Halt {
							stateStr = "HALT"
						}
						stackOut := make([]any, 0)
						notifOut := make([]any, 0)
						if stateStr == "HALT" {
							for _, item := range aer.Stack {
								stackOut = append(stackOut, encodeStackItem(item))
							}
							for _, ev := range aer.Events {
								rawArgs := ev.Item.Value().([]stackitem.Item)
								args := make([]any, 0, len(rawArgs))
								for _, a := range rawArgs {
									args = append(args, encodeStackItem(a))
								}
								notifOut = append(notifOut, map[string]any{
									"hash":       uint160ToDisplay(ev.ScriptHash),
									"event_name": ev.Name,
									"state":      args,
								})
							}
						}
						var faultVal any
						if stateStr == "FAULT" && aer.FaultException != "" {
							faultVal = aer.FaultException
						}
						blockTxResults = append(blockTxResults, map[string]any{
							"vm_state":      stateStr,
							"fee_consumed":  aer.GasConsumed,
							"fault":         faultVal,
							"result_stack":  stackOut,
							"notifications": notifOut,
						})
					}
					blkObj["tx_results"] = blockTxResults
				}
				perBlock = append(perBlock, blkObj)
			}
			icEnd, err := bc.GetTestVM(trigger.Application, nil, nil)
			if err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			return map[string]any{
				"per_block":     perBlock,
				"final_storage": dumpContractStorage(icEnd.DAO.GetPrivate().Store, icEnd.DAO.Version.StoragePrefix),
			}
		}
	}

	bc, _, cfg, _, err := newChainFromReq(req)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	icInit, err := bc.GetTestVM(trigger.Application, nil, nil)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	baseDAO := icInit.DAO.GetPrivate()
	if err := seedStorage(baseDAO.Store, req); err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	if err := seedBalancesAndBlocks(baseDAO.Store, req); err != nil {
		return map[string]any{"harness_error": err.Error()}
	}

	if single {
		blockSpecs = []map[string]any{req}
	}
	var mptStore *storage.MemCachedStore
	var mptRoot util.Uint256
	if withMpt || single {
		mptStore = storage.NewMemCachedStore(storage.NewMemoryStore())
		mptRoot = seedInitialMpt(baseDAO.Store, baseDAO.Version.StoragePrefix, mptStore)
	}

	prevHash := bc.GetHeaderHash(0)
	perBlock := make([]any, 0, len(blockSpecs)+1)
	if !single {
		perBlock = append(perBlock, map[string]any{
			"index":      0,
			"hash":       uint256ToDisplay(prevHash),
			"state_root": hex.EncodeToString(mptRoot.BytesBE()),
		})
	}
	allTxResults := make([]any, 0)
	for i, spec := range blockSpecs {
		idx := uint32(getInt64(spec, "block_index", int64(i+1)))
		ts := blockTimestamp(spec, i)
		primaryIdx := byte(getInt64(spec, "primary_index", 0))
		b := buildPersistingBlock(cfg, prevHash, idx, ts)
		b.PrimaryIndex = primaryIdx

		txField := "txs"
		if _, ok := spec["txs"]; !ok {
			if _, ok2 := spec["txs_hex"]; ok2 {
				txField = "txs_hex"
			}
		}
		if txHexes, ok := spec[txField].([]any); ok {
			txHashes := make([]util.Uint256, 0, len(txHexes))
			for _, x := range txHexes {
				raw, err := hex.DecodeString(x.(string))
				if err != nil {
					return map[string]any{"harness_error": err.Error()}
				}
				tx := &transaction.Transaction{}
				br := gio.NewBinReaderFromBuf(raw)
				tx.DecodeBinary(br)
				if br.Err != nil {
					return map[string]any{"harness_error": br.Err.Error()}
				}
				b.Transactions = append(b.Transactions, tx)
				txHashes = append(txHashes, tx.Hash())
			}
			if len(txHashes) > 0 {
				b.MerkleRoot = hash.CalcMerkleRoot(txHashes)
			}
		}

		blockDAO := baseDAO.GetPrivate()
		icOn, err := bc.GetTestVM(trigger.OnPersist, nil, b)
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
		icOn.DAO = blockDAO
		icOn.VM.LoadScriptWithFlags(onPersistScript, callflag.All)
		if err := icOn.Exec(); err != nil {
			return map[string]any{"harness_error": fmt.Sprintf("OnPersist fault: %v", err)}
		}

		blockTxResults := make([]any, 0, len(b.Transactions))
		txDAO := blockDAO.GetPrivate()
		for _, tx := range b.Transactions {
			ic, err := bc.GetTestVM(trigger.Application, tx, b)
			if err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			ic.DAO = txDAO
			ic.VM.SetGasLimit(tx.SystemFee)
			ic.VM.LoadScriptWithFlags(tx.Script, callflag.All)
			execErr := ic.Exec()

			stateStr := "FAULT"
			if ic.VM.HasHalted() {
				stateStr = "HALT"
			}
			stackOut := make([]any, 0)
			notifOut := make([]any, 0)
			if stateStr == "HALT" {
				items := ic.VM.Estack().ToArray()
				for _, item := range items {
					stackOut = append(stackOut, encodeStackItem(item))
				}
				for _, n := range ic.Notifications {
					rawArgs := n.Item.Value().([]stackitem.Item)
					args := make([]any, 0, len(rawArgs))
					for _, a := range rawArgs {
						args = append(args, encodeStackItem(a))
					}
					notifOut = append(notifOut, map[string]any{
						"hash":       uint160ToDisplay(n.ScriptHash),
						"event_name": n.Name,
						"state":      args,
					})
				}
				blockDAO.Store.PersistPrivate(txDAO.Store)
			}
			txDAO = blockDAO.GetPrivate()

			var faultVal any
			if stateStr == "FAULT" && execErr != nil {
				faultVal = execErr.Error()
			}
			txObj := map[string]any{
				"vm_state":      stateStr,
				"fee_consumed":  ic.VM.GasConsumed(),
				"fault":         faultVal,
				"result_stack":  stackOut,
				"notifications": notifOut,
			}
			blockTxResults = append(blockTxResults, txObj)
			allTxResults = append(allTxResults, txObj)
		}

		icPost, err := bc.GetTestVM(trigger.PostPersist, nil, b)
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
		icPost.DAO = blockDAO
		icPost.VM.LoadScriptWithFlags(postPersistScript, callflag.All)
		if err := icPost.Exec(); err != nil {
			return map[string]any{"harness_error": fmt.Sprintf("PostPersist fault: %v", err)}
		}

		if withMpt || single {
			mptRoot = applyMptChanges(mptStore, mptRoot, blockDAO.Store, blockDAO.Version.StoragePrefix)
		}
		baseDAO.Store.PersistPrivate(blockDAO.Store)
		prevHash = b.Hash()

		if !single {
			blkObj := map[string]any{
				"index":      int(idx),
				"hash":       uint256ToDisplay(prevHash),
				"state_root": hex.EncodeToString(mptRoot.BytesBE()),
			}
			if includeTxResults {
				blkObj["tx_results"] = blockTxResults
			}
			perBlock = append(perBlock, blkObj)
		}
	}

	if single {
		return map[string]any{
			"tx_results": allTxResults,
			"state_root": hex.EncodeToString(mptRoot.BytesBE()),
			"storage":    dumpContractStorage(baseDAO.Store, baseDAO.Version.StoragePrefix),
		}
	}

	return map[string]any{
		"per_block":     perBlock,
		"final_storage": dumpContractStorage(baseDAO.Store, baseDAO.Version.StoragePrefix),
	}
}

func dumpContractStorage(st storage.Store, prefix storage.KeyPrefix) []any {
	type kvRow struct {
		id  int32
		key string
		val string
	}
	kvs := make([]kvRow, 0, 64)
	st.Seek(storage.SeekRange{Prefix: []byte{byte(prefix)}}, func(k, v []byte) bool {
		if len(k) < 5 {
			return true
		}
		cid := int32(binary.LittleEndian.Uint32(k[1:5]))
		if cid == -4 {
			return true
		}
		kvs = append(kvs, kvRow{
			id:  cid,
			key: hex.EncodeToString(k[5:]),
			val: hex.EncodeToString(v),
		})
		return true
	})
	sort.Slice(kvs, func(i, j int) bool {
		if kvs[i].id != kvs[j].id {
			return kvs[i].id < kvs[j].id
		}
		return kvs[i].key < kvs[j].key
	})
	out := make([]any, 0, len(kvs))
	for _, e := range kvs {
		out = append(out, map[string]any{
			"id":        e.id,
			"key_hex":   e.key,
			"value_hex": e.val,
		})
	}
	return out
}

func seedBalancesAndBlocks(st storage.Store, req map[string]any) error {
	adjustSupply := func(contractID int32, delta *big.Int) error {
		key := makeStorageKey(contractID, []byte{11})
		cur := big.NewInt(0)
		if raw, err := st.Get(key); err == nil && len(raw) > 0 {
			cur = bigIntFromLE(raw)
		}
		next := new(big.Int).Add(cur, delta)
		return st.PutChangeSet(nil, map[string][]byte{string(key): bigIntToLE(next)})
	}
	if gasRaw, ok := req["gas_balances"].([]any); ok {
		for _, item := range gasRaw {
			m := item.(map[string]any)
			acct, err := hex.DecodeString(getString(m, "account", ""))
			if err != nil {
				return err
			}
			amt, ok := new(big.Int).SetString(getString(m, "amount", "0"), 10)
			if !ok {
				return fmt.Errorf("bad gas balance amount")
			}
			key := makeStorageKey(-6, append([]byte{20}, acct...))
			oldAmt := big.NewInt(0)
			if raw, err := st.Get(key); err == nil && len(raw) > 0 {
				if si, serr := stackitem.Deserialize(raw); serr == nil {
					if elems, eok := si.Value().([]stackitem.Item); eok && len(elems) > 0 {
						if bi, berr := elems[0].TryInteger(); berr == nil {
							oldAmt = bi
						}
					}
				}
			}
			val, err := stackitem.Serialize(stackitem.NewStruct([]stackitem.Item{stackitem.NewBigInteger(amt)}))
			if err != nil {
				return err
			}
			if err := st.PutChangeSet(nil, map[string][]byte{string(key): val}); err != nil {
				return err
			}
			if err := adjustSupply(-6, new(big.Int).Sub(amt, oldAmt)); err != nil {
				return err
			}
		}
	}
	if neoRaw, ok := req["neo_balances"].([]any); ok {
		for _, item := range neoRaw {
			m := item.(map[string]any)
			acct, err := hex.DecodeString(getString(m, "account", ""))
			if err != nil {
				return err
			}
			amt, ok := new(big.Int).SetString(getString(m, "amount", "0"), 10)
			if !ok {
				return fmt.Errorf("bad neo balance amount")
			}
			key := makeStorageKey(-5, append([]byte{20}, acct...))
			oldAmt := big.NewInt(0)
			if raw, err := st.Get(key); err == nil && len(raw) > 0 {
				if si, serr := stackitem.Deserialize(raw); serr == nil {
					if elems, eok := si.Value().([]stackitem.Item); eok && len(elems) > 0 {
						if bi, berr := elems[0].TryInteger(); berr == nil {
							oldAmt = bi
						}
					}
				}
			}
			val, err := stackitem.Serialize(stackitem.NewStruct([]stackitem.Item{
				stackitem.NewBigInteger(amt),
				stackitem.NewBigInteger(big.NewInt(0)),
				stackitem.Null{},
				stackitem.NewBigInteger(big.NewInt(0)),
			}))
			if err != nil {
				return err
			}
			if err := st.PutChangeSet(nil, map[string][]byte{string(key): val}); err != nil {
				return err
			}
			if err := adjustSupply(-5, new(big.Int).Sub(amt, oldAmt)); err != nil {
				return err
			}
		}
	}
	if blkRaw, ok := req["blocked_accounts"].([]any); ok {
		for _, item := range blkRaw {
			acct, err := hex.DecodeString(item.(string))
			if err != nil {
				return err
			}
			key := makeStorageKey(-7, append([]byte{15}, acct...))
			if _, err := st.Get(key); err != nil {
				if err := st.PutChangeSet(nil, map[string][]byte{string(key): make([]byte, 8)}); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

func bigIntFromLE(b []byte) *big.Int {
	if len(b) == 0 {
		return big.NewInt(0)
	}
	rev := make([]byte, len(b))
	for i := range b {
		rev[len(b)-1-i] = b[i]
	}
	if rev[0]&0x80 == 0 {
		return new(big.Int).SetBytes(rev)
	}
	inv := make([]byte, len(rev))
	for i := range rev {
		inv[i] = ^rev[i]
	}
	mag := new(big.Int).SetBytes(inv)
	mag.Add(mag, big.NewInt(1))
	return mag.Neg(mag)
}

func bigIntToLE(v *big.Int) []byte {
	if v.Sign() == 0 {
		return []byte{}
	}
	if v.Sign() > 0 {
		be := v.Bytes()
		extra := 0
		if be[0]&0x80 != 0 {
			extra = 1
		}
		out := make([]byte, len(be)+extra)
		for i := range be {
			out[i] = be[len(be)-1-i]
		}
		return out
	}
	abs := new(big.Int).Neg(v)
	abs.Sub(abs, big.NewInt(1))
	be := abs.Bytes()
	extra := 0
	if len(be) == 0 || be[0]&0x80 != 0 {
		extra = 1
	}
	out := make([]byte, len(be)+extra)
	for i := range be {
		out[i] = ^be[len(be)-1-i]
	}
	if extra == 1 {
		out[len(out)-1] = 0xFF
	}
	return out
}

func seedInitialMpt(st storage.Store, prefix storage.KeyPrefix, mptStore *storage.MemCachedStore) util.Uint256 {
	tr := mpt.NewTrie(nil, mpt.ModeAll, mptStore)
	st.Seek(storage.SeekRange{Prefix: []byte{byte(prefix)}}, func(k, v []byte) bool {
		if len(k) < 5 {
			return true
		}
		_ = tr.Put(k[1:], v)
		return true
	})
	tr.Flush(0)
	return tr.StateRoot()
}

func applyMptChanges(mptStore *storage.MemCachedStore, prev util.Uint256, blockCache *storage.MemCachedStore, prefix storage.KeyPrefix) util.Uint256 {
	var rootNode mpt.Node
	if prev != (util.Uint256{}) {
		rootNode = mpt.NewHashNode(prev)
	}
	tr := mpt.NewTrie(rootNode, mpt.ModeAll, mptStore)
	batch := blockCache.GetBatch()
	for _, p := range batch.Put {
		if len(p.Key) < 5 || p.Key[0] != byte(prefix) {
			continue
		}
		_ = tr.Put(p.Key[1:], p.Value)
	}
	for _, d := range batch.Deleted {
		if len(d.Key) < 5 || d.Key[0] != byte(prefix) {
			continue
		}
		_ = tr.Delete(d.Key[1:])
	}
	tr.Flush(0)
	return tr.StateRoot()
}

func handleParseManifest(req map[string]any) map[string]any {
	raw, err := hex.DecodeString(getString(req, "manifest_hex", ""))
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	var m manifest.Manifest
	if err := json.Unmarshal(raw, &m); err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	si, err := m.ToStackItem()
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	b, err := stackitem.Serialize(si)
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error()}
	}
	return map[string]any{"ok": true, "stack_item_hex": hex.EncodeToString(b)}
}

func encodeTraceItem(item stackitem.Item, depth int) map[string]any {
	if item == nil {
		return map[string]any{"t": "Null"}
	}
	switch v := item.(type) {
	case stackitem.Null:
		return map[string]any{"t": "Null"}
	case stackitem.Bool:
		return map[string]any{"t": "Boolean", "v": bool(v)}
	case *stackitem.BigInteger:
		bi, _ := v.TryInteger()
		return map[string]any{"t": "Integer", "v": bi.String()}
	case *stackitem.ByteArray:
		b := *v
		if len(b) > 64 {
			b = b[:64]
		}
		return map[string]any{"t": "ByteString", "v": hex.EncodeToString(b)}
	case *stackitem.Buffer:
		b := *v
		if len(b) > 64 {
			b = b[:64]
		}
		return map[string]any{"t": "Buffer", "v": hex.EncodeToString(b)}
	case *stackitem.Struct:
		elems := v.Value().([]stackitem.Item)
		if depth <= 0 {
			return map[string]any{"t": "Struct", "len": len(elems)}
		}
		n := len(elems)
		if n > 8 {
			n = 8
		}
		out := make([]any, 0, n)
		for i := 0; i < n; i++ {
			out = append(out, encodeTraceItem(elems[i], depth-1))
		}
		return map[string]any{"t": "Struct", "v": out}
	case *stackitem.Array:
		elems := v.Value().([]stackitem.Item)
		if depth <= 0 {
			return map[string]any{"t": "Array", "len": len(elems)}
		}
		n := len(elems)
		if n > 8 {
			n = 8
		}
		out := make([]any, 0, n)
		for i := 0; i < n; i++ {
			out = append(out, encodeTraceItem(elems[i], depth-1))
		}
		return map[string]any{"t": "Array", "v": out}
	case *stackitem.Map:
		elems := v.Value().([]stackitem.MapElement)
		return map[string]any{"t": "Map", "len": len(elems)}
	case *stackitem.Pointer:
		return map[string]any{"t": "Pointer", "v": v.Position()}
	default:
		return map[string]any{"t": "Interop"}
	}
}

func encodeStackItem(item stackitem.Item) map[string]any {
	if item == nil {
		return map[string]any{"t": "Null"}
	}
	switch v := item.(type) {
	case stackitem.Null:
		return map[string]any{"t": "Null"}
	case stackitem.Bool:
		return map[string]any{"t": "Boolean", "v": bool(v)}
	case *stackitem.BigInteger:
		bi, _ := v.TryInteger()
		return map[string]any{"t": "Integer", "v": bi.String()}
	case *stackitem.ByteArray:
		return map[string]any{"t": "ByteString", "v": hex.EncodeToString(*v)}
	case *stackitem.Buffer:
		return map[string]any{"t": "Buffer", "v": hex.EncodeToString(*v)}
	case *stackitem.Struct:
		elems := v.Value().([]stackitem.Item)
		out := make([]any, 0, len(elems))
		for _, c := range elems {
			out = append(out, encodeStackItem(c))
		}
		return map[string]any{"t": "Struct", "v": out}
	case *stackitem.Array:
		elems := v.Value().([]stackitem.Item)
		out := make([]any, 0, len(elems))
		for _, c := range elems {
			out = append(out, encodeStackItem(c))
		}
		return map[string]any{"t": "Array", "v": out}
	case *stackitem.Map:
		elems := v.Value().([]stackitem.MapElement)
		pairs := make([]any, 0, len(elems))
		for _, e := range elems {
			pairs = append(pairs, []any{encodeStackItem(e.Key), encodeStackItem(e.Value)})
		}
		return map[string]any{"t": "Map", "v": pairs}
	case *stackitem.Pointer:
		return map[string]any{"t": "Pointer", "v": v.Position()}
	default:
		return map[string]any{"t": "Interop"}
	}
}

func getString(m map[string]any, k, def string) string {
	if v, ok := m[k].(string); ok {
		return v
	}
	return def
}

func getInt64(m map[string]any, k string, def int64) int64 {
	if v, ok := m[k].(float64); ok {
		return int64(v)
	}
	return def
}

func getBool(m map[string]any, k string, def bool) bool {
	if v, ok := m[k].(bool); ok {
		return v
	}
	return def
}
