// One actor's observation. Another validator can have a different view or
// receive a different valid set of votes. Never add these values across nodes.
import { badge, fmt, note, pairs, t } from './base.js';

export function initialSyncHint(gate) {
  const peers = gate?.initial_sync_peers, min = gate?.min_sync_peers;
  if (!Number.isSafeInteger(peers) || !Number.isSafeInteger(min) ||
      min > 0xffff || peers < 0 || peers >= min) return '';
  const counts = fmt(peers)+' / '+fmt(min);
  return t(`dBFT 初次同步的对等节点不足（${counts}）。请检查种子节点和 P2P 连接，节点会自动重试。`,
    `Not enough peers for initial dBFT sync (${counts}). Check configured seeds and P2P connections. The node retries automatically.`);
}

export function splitVotes(p) {
  return p?.waiting_for_view && p.height_commits > 0 && p.commits < p.quorum &&
    p.change_view_votes != null && p.change_view_votes < p.quorum && !p.block_assembled;
}

function advice(p) {
  if (splitVotes(p)) return t(
    '本机正在请求换视图，已有节点发出提交票。若持续不出块，请核对各席位的高度和连接，恢复离线的原验证人。保留签名记录。',
    'This validator requested a view change while commits exist. If blocks stall, check heights and connections, restore the original offline validators and retain signing records.');
  if (p.proposal_rejected) return t(
    '本机拒绝了提案。请查看共识日志中的拒绝原因，再核对相关交易。',
    'This validator rejected the proposal. Check the consensus log for the reason before reviewing the transactions.');
  if (p.missing_transactions > 0) return t(
    '提案仍缺交易。若数量没有下降，请检查对等连接和交易同步日志。',
    'Some proposed transactions are missing. If the count persists, check peer connections and transaction sync logs.');
  return '';
}

export function roundProgress(p, height) {
  if (!p || p.height !== height || !Number.isSafeInteger(height) || p.quorum < 1) return '';
  const stage = p.block_assembled ? t('已组块','Block assembled')
    : p.proposal_rejected ? t('提案已拒绝','Proposal rejected')
    : !p.proposal_received ? t('等待提案','Awaiting proposal')
    : p.missing_transactions > 0 ? t('补取交易','Fetching transactions')
    : p.commits ? t('提交','Commit') : t('准备','Prepare');
  const votes = count => fmt(count) + ' / ' + fmt(p.quorum);
  const hint = advice(p);
  const rows = [
    [t('共识轮次','Consensus round'),'#' + fmt(height) + ' · V' + fmt(p.view) + ' · ' + badge(stage,hint?'warn':'info')],
    [t('本机 / 主节点','Local / primary index'),fmt(p.seat) + ' / ' + fmt(p.primary)],
    [t('本高度已观察席位','Seats seen at this height'),fmt(p.observed_seats) + t('（含本机）',' (incl. local)')],
    [t('准备票 / 门槛','Prepare / quorum'),votes(p.preparations)],
    [t('本轮提交票 / 门槛','Commit / quorum'),votes(p.commits)],
  ];
  if (p.height_commits > p.commits) rows.push([
    t('本高度提交记录','Commit records at height'),
    fmt(p.height_commits) + ' ' + t('含其他视图及待核验票','including other views and pending checks'),
  ]);
  if (p.change_view_votes != null) rows.push([
    t('换至 V','Change to V') + fmt(p.view+1) + t(' 或更高',' or later'),
    votes(p.change_view_votes) + (p.requested_view == null ? '' : t(' · 本机请求 V',' · Requested V') + fmt(p.requested_view)),
  ]);
  rows.push([t('提案待取交易','Missing transactions'),fmt(p.missing_transactions)]);
  return '<div class="round-votes">' + (hint ? note(hint,'warn') : '') + pairs(rows) + '</div>';
}
