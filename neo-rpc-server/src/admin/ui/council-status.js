// Deployment, the session grants and an observed committee seat are separate
// facts. This panel only links to existing views. It never requests a review.
import { S, badge, councilNode, fmt, sampledRole, section, stale, t } from './base.js';

function identity(health) {
  if (health === undefined) return '';
  const role = sampledRole(health);
  if (role?.role === 'council') {
    const at = 'H' + fmt(role.observed_height) + ' · ';
    if (role.committee === true && role.state === 'committee_member') {
      return badge(at + t('委员会成员','Committee member'),'info');
    }
    if (role.state === 'observer' && role.committee === false) {
      return badge(at + t('非委员','Not a member'));
    }
    if (role.state === 'observer' && role.committee === null) {
      return badge(at + t('未指定身份','No identity set'));
    }
  }
  return badge(t('身份未确认','Membership unknown'));
}

const permissions = label => `<button class="text" data-go="access" data-arg="otp">${label}</button>`;

function model(cap, session) {
  const assistant = `<button class="text" data-go="assistant">${t('AI 助手','AI assistant')}</button>`;
  if (!cap.diagnostics) return badge(t('未编译','Not built')) + assistant;
  const settings = cap.profile
    ? `<button class="text" data-go="assistant" data-arg="model">${t('模型设置','Model settings')}</button>`
    : assistant;
  if (!cap.transaction_advisor) return badge(t('模型未启用','Model inactive')) + settings;
  return session.model_analysis_enabled
    ? badge(t('已授权','Authorized'),'info') + settings
    : badge(t('未授权','Not authorized')) + permissions(t('分析授权','Review permissions'));
}

function signing(cap, session) {
  if (cap.sign) {
    const status = session.signing_enabled ? badge(t('已授权','Authorized'),'info')
      : session.otp_enabled ? badge(t('未授权','Not authorized'))
      : badge(t('需绑定验证器','Authenticator required'));
    return status + permissions(t('签名授权','Signing permissions'));
  }
  if (!cap.profile) return badge(t('需配置文件','Profile required'));
  if (!cap.wallet || !cap.attach || !cap.signers) return badge(t('由主机管理','Managed on host'));
  return badge(t('未启用','Off')) +
    `<button class="text" data-go="keys" data-arg="wallet">${t('钱包','Wallet')}</button>
     <button class="text" data-go="keys" data-arg="signers">${t('签名器','Signers')}</button>`;
}

export function councilStatus(health) {
  if (!councilNode()) return '';
  const cap = S.overview.capabilities || {}, session = S.session || {};
  const expired = stale(S.overview);
  const review = !expired && cap.council_inspection ? t('本机审阅','Review locally') : t('查看审阅页','Open review');
  const status = expired ? badge(t('数据过期，请刷新','Stale data. Refresh to retry.'),'warn') :
    `<div class="two">
      <div class="actions"><strong>${t('AI 解读','AI review')}</strong>${model(cap,session)}</div>
      <div class="actions"><strong>${t('手动签名','Manual signing')}</strong>${signing(cap,session)}</div>
    </div>`;
  return section(t('委员会治理','Council governance'),status,
    `<div class="actions">${expired ? '' : identity(health)}
      <button class="text" data-go="roles">${t('核对身份','Check identity')}</button>
      <button class="primary" data-go="council">${review}</button></div>`);
}
