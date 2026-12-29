package main

import (
	"crypto/elliptic"
	"encoding/hex"
	"fmt"
	"iter"
	"sort"
	"time"

	"github.com/nspcc-dev/dbft"
	"github.com/nspcc-dev/neo-go/pkg/core"
	"github.com/nspcc-dev/neo-go/pkg/core/storage"
	"github.com/nspcc-dev/neo-go/pkg/core/transaction"
	"github.com/nspcc-dev/neo-go/pkg/crypto/keys"
	gio "github.com/nspcc-dev/neo-go/pkg/io"
	"github.com/nspcc-dev/neo-go/pkg/network/payload"
	"github.com/nspcc-dev/neo-go/pkg/smartcontract"
	"github.com/nspcc-dev/neo-go/pkg/util"
)

type virtualTimer struct {
	now    time.Time
	height uint32
	view   byte
	ch     chan time.Time
}

func (t *virtualTimer) Now() time.Time                                { return t.now }
func (t *virtualTimer) Reset(height uint32, view byte, _ time.Duration) { t.height = height; t.view = view }
func (t *virtualTimer) Extend(_ time.Duration)                        {}
func (t *virtualTimer) Height() uint32                                { return t.height }
func (t *virtualTimer) View() byte                                    { return t.view }
func (t *virtualTimer) C() <-chan time.Time                           { return t.ch }

type fsmPrepReq struct {
	ts      uint64
	nonce   uint64
	txs     []*transaction.Transaction
	missing map[util.Uint256]int
}

func (m *fsmPrepReq) Timestamp() uint64 { return m.ts }
func (m *fsmPrepReq) Nonce() uint64     { return m.nonce }
func (m *fsmPrepReq) Transactions() ([]*transaction.Transaction, map[util.Uint256]int) {
	return m.txs, m.missing
}

type fsmPrepResp struct{ hash util.Uint256 }

func (m *fsmPrepResp) PreparationHash() util.Uint256 { return m.hash }

type fsmCV struct {
	newView byte
	reason  dbft.ChangeViewReason
	ts      uint64
}

func (m *fsmCV) NewViewNumber() byte            { return m.newView }
func (m *fsmCV) SetNewViewNumber(v byte)        { m.newView = v }
func (m *fsmCV) Reason() dbft.ChangeViewReason  { return m.reason }
func (m *fsmCV) SetReason(r dbft.ChangeViewReason) { m.reason = r }
func (m *fsmCV) Timestamp() uint64              { return m.ts }
func (m *fsmCV) SetTimestamp(ts uint64)         { m.ts = ts }

type fsmCommit struct{ sig []byte }

func (m *fsmCommit) Signature() []byte { return m.sig }

type fsmRecReq struct{ ts uint64 }

func (m *fsmRecReq) Timestamp() uint64 { return m.ts }

type fsmRecMsg struct {
	cvs     []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction]
	preps   []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction]
	commits []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction]
	req     dbft.ConsensusPayload[util.Uint256, *transaction.Transaction]
	ph      *util.Uint256
}

func (m *fsmRecMsg) AddPayload(p dbft.ConsensusPayload[util.Uint256, *transaction.Transaction]) {
	switch p.Type() {
	case dbft.ChangeViewType:
		m.cvs = append(m.cvs, p)
	case dbft.PrepareRequestType:
		m.req = p
	case dbft.PrepareResponseType:
		m.preps = append(m.preps, p)
	case dbft.CommitType:
		m.commits = append(m.commits, p)
	}
}
func (m *fsmRecMsg) GetPrepareRequest(_ dbft.ConsensusPayload[util.Uint256, *transaction.Transaction], _ []dbft.PublicKey, _ uint16) dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
	return m.req
}
func (m *fsmRecMsg) GetPrepareResponses(_ dbft.ConsensusPayload[util.Uint256, *transaction.Transaction], _ []dbft.PublicKey) []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
	return m.preps
}
func (m *fsmRecMsg) GetChangeViews(_ dbft.ConsensusPayload[util.Uint256, *transaction.Transaction], _ []dbft.PublicKey) []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
	return m.cvs
}
func (m *fsmRecMsg) GetPreCommits(_ dbft.ConsensusPayload[util.Uint256, *transaction.Transaction], _ []dbft.PublicKey) []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
	return nil
}
func (m *fsmRecMsg) GetCommits(_ dbft.ConsensusPayload[util.Uint256, *transaction.Transaction], _ []dbft.PublicKey) []dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
	return m.commits
}
func (m *fsmRecMsg) PreparationHash() *util.Uint256        { return m.ph }
func (m *fsmRecMsg) SetPreparationHash(ph *util.Uint256)   { m.ph = ph }

type fsmPayload struct {
	typ    dbft.MessageType
	height uint32
	view   byte
	vidx   uint16
	body   any
}

func (p *fsmPayload) ViewNumber() byte                                { return p.view }
func (p *fsmPayload) SetViewNumber(v byte)                            { p.view = v }
func (p *fsmPayload) Type() dbft.MessageType                          { return p.typ }
func (p *fsmPayload) Payload() any                                    { return p.body }
func (p *fsmPayload) GetChangeView() dbft.ChangeView                  { v, _ := p.body.(*fsmCV); return v }
func (p *fsmPayload) GetPrepareRequest() dbft.PrepareRequest[util.Uint256, *transaction.Transaction] {
	v, _ := p.body.(*fsmPrepReq)
	return v
}
func (p *fsmPayload) GetPrepareResponse() dbft.PrepareResponse[util.Uint256] {
	v, _ := p.body.(*fsmPrepResp)
	return v
}
func (p *fsmPayload) GetPreCommit() dbft.PreCommit                    { return nil }
func (p *fsmPayload) GetCommit() dbft.Commit                          { v, _ := p.body.(*fsmCommit); return v }
func (p *fsmPayload) GetRecoveryRequest() dbft.RecoveryRequest        { v, _ := p.body.(*fsmRecReq); return v }
func (p *fsmPayload) GetRecoveryMessage() dbft.RecoveryMessage[util.Uint256, *transaction.Transaction] {
	v, _ := p.body.(*fsmRecMsg)
	return v
}
func (p *fsmPayload) ValidatorIndex() uint16                          { return p.vidx }
func (p *fsmPayload) SetValidatorIndex(i uint16)                      { p.vidx = i }
func (p *fsmPayload) Height() uint32                                  { return p.height }
func (p *fsmPayload) Hash() util.Uint256                              { return util.Uint256{byte(p.typ), p.view, byte(p.vidx)} }

type fsmBlock struct {
	idx     uint32
	prev    util.Uint256
	primary byte
	ts      uint64
	nonce   uint64
	txs     []*transaction.Transaction
	sig     []byte
}

func (b *fsmBlock) Hash() util.Uint256                            { return util.Uint256{byte(b.idx), b.primary} }
func (b *fsmBlock) PrevHash() util.Uint256                        { return b.prev }
func (b *fsmBlock) MerkleRoot() util.Uint256                      { return util.Uint256{} }
func (b *fsmBlock) Index() uint32                                 { return b.idx }
func (b *fsmBlock) SetTransactions(txs []*transaction.Transaction) { b.txs = txs }
func (b *fsmBlock) Transactions() []*transaction.Transaction      { return b.txs }
func (b *fsmBlock) Sign(_ dbft.PrivateKey) error                  { b.sig = make([]byte, 64); return nil }
func (b *fsmBlock) Verify(_ dbft.PublicKey, _ []byte) error       { return nil }
func (b *fsmBlock) Signature() []byte                             { return b.sig }
func (b *fsmBlock) Header() dbft.Block[util.Uint256, *transaction.Transaction] {
	return b
}

func dbftMsgName(t dbft.MessageType) string {
	switch t {
	case dbft.ChangeViewType:
		return "ChangeView"
	case dbft.PrepareRequestType:
		return "PrepareRequest"
	case dbft.PrepareResponseType:
		return "PrepareResponse"
	case dbft.CommitType:
		return "Commit"
	case dbft.RecoveryRequestType:
		return "RecoveryRequest"
	case dbft.RecoveryMessageType:
		return "RecoveryMessage"
	default:
		return fmt.Sprintf("Unknown(0x%02x)", byte(t))
	}
}

func dbftReasonName(r dbft.ChangeViewReason) string {
	switch r {
	case dbft.CVTimeout:
		return "Timeout"
	case dbft.CVChangeAgreement:
		return "ChangeAgreement"
	case dbft.CVTxNotFound:
		return "TxNotFound"
	case dbft.CVTxRejectedByPolicy:
		return "TxRejectedByPolicy"
	case dbft.CVTxInvalid:
		return "TxInvalid"
	case dbft.CVBlockRejectedByPolicy:
		return "BlockRejectedByPolicy"
	default:
		return "Unknown"
	}
}

func handleConsensusFsm(req map[string]any) map[string]any {
	hf := getString(req, "hardfork", "huyao")
	myIndex := int(getInt64(req, "my_index", 0))
	startTsMs := uint64(getInt64(req, "start_timestamp", int64(defaultTimestampMs)))

	privRawList, ok := req["validator_privkeys_hex"].([]any)
	if !ok || len(privRawList) == 0 {
		return map[string]any{"harness_error": "missing validator_privkeys_hex"}
	}
	type keyPair struct {
		priv *keys.PrivateKey
		pub  *keys.PublicKey
	}
	pairs := make([]keyPair, 0, len(privRawList))
	for _, x := range privRawList {
		b, err := hex.DecodeString(x.(string))
		if err != nil || len(b) != 32 {
			return map[string]any{"harness_error": "bad validator private key"}
		}
		pk, err := keys.NewPrivateKeyFromBytes(b)
		if err != nil {
			return map[string]any{"harness_error": err.Error()}
		}
		pairs = append(pairs, keyPair{priv: pk, pub: pk.PublicKey()})
	}
	sort.Slice(pairs, func(i, j int) bool {
		return pairs[i].pub.Cmp(pairs[j].pub) < 0
	})
	privs := make([]*keys.PrivateKey, 0, len(pairs))
	pubs := make([]dbft.PublicKey, 0, len(pairs))
	keyList := make(keys.PublicKeys, 0, len(pairs))
	hashToIdx := make(map[util.Uint160]uint16, len(pairs))
	for i, p := range pairs {
		privs = append(privs, p.priv)
		pubs = append(pubs, p.pub)
		keyList = append(keyList, p.pub)
		hashToIdx[p.pub.GetScriptHash()] = uint16(i)
	}
	if myIndex < 0 || myIndex >= len(privs) {
		return map[string]any{"harness_error": "my_index out of range"}
	}

	bc, _, cfg, _, err := newChain(hf)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	cfg.SkipBlockVerification = true
	mem := storage.NewMemoryStore()
	bc, err = core.NewBlockchain(mem, cfg, nopLogger)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}
	go bc.Run()
	defer bc.Close()
	prevHash := bc.GetHeaderHash(0)
	curHeight := uint32(0)
	if blocksRaw, ok := req["blocks"].([]any); ok {
		for _, item := range blocksRaw {
			spec, ok := item.(map[string]any)
			if !ok {
				continue
			}
			curHeight++
			ts := uint64(getInt64(spec, "timestamp", int64(startTsMs+uint64(curHeight)*15000)))
			b := buildPersistingBlock(cfg, prevHash, curHeight, ts)
			b.PrimaryIndex = byte(getInt64(spec, "primary_index", 0))
			if err := attachTxsFromSpec(b, spec); err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			if err := bc.AddBlock(b); err != nil {
				return map[string]any{"harness_error": err.Error()}
			}
			prevHash = b.Hash()
		}
	}

	m := smartcontract.GetDefaultHonestNodeCount(len(keyList))
	redeem, _ := smartcontract.CreateMultiSigRedeemScript(m, keyList)
	nextConsensus := util.Uint160(hash160(redeem))
	_ = elliptic.P256()

	tm := &virtualTimer{now: time.UnixMilli(int64(startTsMs)), ch: make(chan time.Time)}
	var emittedTypes []string
	var emittedCVs []any
	stepCommitted := false

	svc, err := dbft.New[util.Uint256, *transaction.Transaction](
		dbft.WithLogger[util.Uint256, *transaction.Transaction](nopLogger),
		dbft.WithTimePerBlock[util.Uint256, *transaction.Transaction](func() time.Duration { return 15 * time.Second }),
		dbft.WithTimer[util.Uint256, *transaction.Transaction](tm),
		dbft.WithGetKeyPair[util.Uint256, *transaction.Transaction](func(_ []dbft.PublicKey) (int, dbft.PrivateKey, dbft.PublicKey) {
			return myIndex, privs[myIndex], pubs[myIndex]
		}),
		dbft.WithCurrentHeight[util.Uint256, *transaction.Transaction](func() uint32 { return curHeight }),
		dbft.WithCurrentBlockHash[util.Uint256, *transaction.Transaction](func() util.Uint256 { return prevHash }),
		dbft.WithGetValidators[util.Uint256, *transaction.Transaction](func(_ ...*transaction.Transaction) []dbft.PublicKey { return pubs }),
		dbft.WithGetVerified[util.Uint256, *transaction.Transaction](func() []*transaction.Transaction { return nil }),
		dbft.WithRequestTx[util.Uint256, *transaction.Transaction](func(_ iter.Seq[util.Uint256]) {}),
		dbft.WithStopTxFlow[util.Uint256, *transaction.Transaction](func() {}),
		dbft.WithVerifyBlock[util.Uint256, *transaction.Transaction](func(_ dbft.Block[util.Uint256, *transaction.Transaction]) bool { return true }),
		dbft.WithGetBlock[util.Uint256, *transaction.Transaction](func(_ util.Uint256) dbft.Block[util.Uint256, *transaction.Transaction] { return nil }),
		dbft.WithNewBlockFromContext[util.Uint256, *transaction.Transaction](func(ctx *dbft.Context[util.Uint256, *transaction.Transaction]) dbft.Block[util.Uint256, *transaction.Transaction] {
			return &fsmBlock{
				idx:     ctx.BlockIndex,
				prev:    ctx.PrevHash,
				primary: byte(ctx.PrimaryIndex),
				ts:      ctx.Timestamp,
				nonce:   ctx.Nonce,
			}
		}),
		dbft.WithNewConsensusPayload[util.Uint256, *transaction.Transaction](func(ctx *dbft.Context[util.Uint256, *transaction.Transaction], typ dbft.MessageType, msg any) dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
			return &fsmPayload{typ: typ, height: ctx.BlockIndex, view: ctx.ViewNumber, vidx: uint16(myIndex), body: msg}
		}),
		dbft.WithNewPrepareRequest[util.Uint256, *transaction.Transaction](func(ts, nonce uint64, txs []*transaction.Transaction) dbft.PrepareRequest[util.Uint256, *transaction.Transaction] {
			return &fsmPrepReq{ts: ts, nonce: nonce, txs: txs}
		}),
		dbft.WithNewPrepareResponse[util.Uint256, *transaction.Transaction](func(ph util.Uint256) dbft.PrepareResponse[util.Uint256] {
			return &fsmPrepResp{hash: ph}
		}),
		dbft.WithNewChangeView[util.Uint256, *transaction.Transaction](func(nv byte, r dbft.ChangeViewReason, ts uint64) dbft.ChangeView {
			return &fsmCV{newView: nv, reason: r, ts: ts}
		}),
		dbft.WithNewCommit[util.Uint256, *transaction.Transaction](func(sig []byte) dbft.Commit {
			cp := make([]byte, len(sig))
			copy(cp, sig)
			return &fsmCommit{sig: cp}
		}),
		dbft.WithNewRecoveryRequest[util.Uint256, *transaction.Transaction](func(ts uint64) dbft.RecoveryRequest {
			return &fsmRecReq{ts: ts}
		}),
		dbft.WithNewRecoveryMessage[util.Uint256, *transaction.Transaction](func() dbft.RecoveryMessage[util.Uint256, *transaction.Transaction] {
			return &fsmRecMsg{}
		}),
		dbft.WithBroadcast[util.Uint256, *transaction.Transaction](func(p dbft.ConsensusPayload[util.Uint256, *transaction.Transaction]) {
			emittedTypes = append(emittedTypes, dbftMsgName(p.Type()))
			if p.Type() == dbft.ChangeViewType {
				cv := p.GetChangeView()
				emittedCVs = append(emittedCVs, map[string]any{
					"new_view_number": int(cv.NewViewNumber()),
					"reason":          dbftReasonName(cv.Reason()),
				})
			}
		}),
		dbft.WithProcessBlock[util.Uint256, *transaction.Transaction](func(b dbft.Block[util.Uint256, *transaction.Transaction]) error {
			stepCommitted = true
			curHeight = b.Index()
			prevHash = b.Hash()
			return nil
		}),
	)
	if err != nil {
		return map[string]any{"harness_error": err.Error()}
	}

	svc.Start(startTsMs * 1_000_000)

	snapshot := func() map[string]any {
		ctx := &svc.Context
		respCount := 0
		for _, p := range ctx.PreparationPayloads {
			if p != nil {
				respCount++
			}
		}
		commitCount := 0
		for _, p := range ctx.CommitPayloads {
			if p != nil {
				commitCount++
			}
		}
		if emittedTypes == nil {
			emittedTypes = []string{}
		}
		if emittedCVs == nil {
			emittedCVs = []any{}
		}
		out := map[string]any{
			"block_index":          ctx.BlockIndex,
			"view_number":          int(ctx.ViewNumber),
			"primary_index":        int(ctx.PrimaryIndex),
			"validator_count":      len(ctx.Validators),
			"next_consensus":       uint160ToDisplay(nextConsensus),
			"request_received":     ctx.RequestSentOrReceived(),
			"response_count":       respCount,
			"commit_count":         commitCount,
			"view_changing":        ctx.ViewChanging(),
			"block_committed":      stepCommitted,
			"emitted_types":        emittedTypes,
			"emitted_change_views": emittedCVs,
		}
		emittedTypes = []string{}
		emittedCVs = []any{}
		stepCommitted = false
		return out
	}

	outSteps := make([]any, 0)
	if stepsRaw, ok := req["steps"].([]any); ok {
		for _, item := range stepsRaw {
			step, ok := item.(map[string]any)
			if !ok {
				continue
			}
			action := getString(step, "action", "")
			switch action {
			case "set_time":
				ts := uint64(getInt64(step, "timestamp", int64(startTsMs)))
				tm.now = time.UnixMilli(int64(ts))
				outSteps = append(outSteps, snapshot())
			case "timer":
				ts := uint64(getInt64(step, "timestamp", int64(startTsMs)))
				tm.now = time.UnixMilli(int64(ts))
				svc.OnTimeout(svc.Context.BlockIndex, svc.Context.ViewNumber)
				outSteps = append(outSteps, snapshot())
			case "message":
				raw, err := hex.DecodeString(getString(step, "payload_hex", ""))
				if err != nil {
					return map[string]any{"harness_error": err.Error()}
				}
				var ext payload.Extensible
				br := gio.NewBinReaderFromBuf(raw)
				ext.DecodeBinary(br)
				if br.Err != nil {
					return map[string]any{"harness_error": br.Err.Error()}
				}
				vidx, ok := hashToIdx[ext.Sender]
				if !ok {
					vidx = 0
				}
				if p := decodeExtensibleToFsmPayload(ext.Data, vidx); p != nil {
					svc.OnReceive(p)
				}
				outSteps = append(outSteps, snapshot())
			case "snapshot":
				outSteps = append(outSteps, snapshot())
			default:
				return map[string]any{"harness_error": "unknown consensus_fsm action: " + action}
			}
		}
	}
	return map[string]any{"steps": outSteps}
}

func decodeExtensibleToFsmPayload(data []byte, fallbackIdx uint16) dbft.ConsensusPayload[util.Uint256, *transaction.Transaction] {
	br := gio.NewBinReaderFromBuf(data)
	typ := dbft.MessageType(br.ReadB())
	h := br.ReadU32LE()
	vidx := uint16(br.ReadB())
	view := br.ReadB()
	if br.Err != nil {
		return nil
	}
	_ = fallbackIdx
	switch typ {
	case dbft.ChangeViewType:
		ts := br.ReadU64LE()
		r := dbft.ChangeViewReason(br.ReadB())
		if br.Err != nil {
			return nil
		}
		return &fsmPayload{typ: typ, height: h, view: view, vidx: vidx, body: &fsmCV{newView: view + 1, reason: r, ts: ts}}
	case dbft.PrepareRequestType:
		_ = br.ReadU32LE()
		var prev util.Uint256
		prev.DecodeBinary(br)
		ts := br.ReadU64LE()
		nonce := br.ReadU64LE()
		cnt := br.ReadVarUint()
		if br.Err != nil {
			return nil
		}
		missing := make(map[util.Uint256]int, cnt)
		txs := make([]*transaction.Transaction, cnt)
		for i := uint64(0); i < cnt; i++ {
			var x util.Uint256
			x.DecodeBinary(br)
			missing[x] = int(i)
		}
		if br.Err != nil {
			return nil
		}
		return &fsmPayload{typ: typ, height: h, view: view, vidx: vidx, body: &fsmPrepReq{ts: ts, nonce: nonce, txs: txs, missing: missing}}
	case dbft.PrepareResponseType:
		var ph util.Uint256
		ph.DecodeBinary(br)
		if br.Err != nil {
			return nil
		}
		return &fsmPayload{typ: typ, height: h, view: view, vidx: vidx, body: &fsmPrepResp{hash: ph}}
	case dbft.CommitType:
		sig := make([]byte, 64)
		br.ReadBytes(sig)
		if br.Err != nil {
			return nil
		}
		return &fsmPayload{typ: typ, height: h, view: view, vidx: vidx, body: &fsmCommit{sig: sig}}
	case dbft.RecoveryRequestType:
		ts := br.ReadU64LE()
		if br.Err != nil {
			return nil
		}
		return &fsmPayload{typ: typ, height: h, view: view, vidx: vidx, body: &fsmRecReq{ts: ts}}
	default:
		return nil
	}
}
