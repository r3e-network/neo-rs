use super::*;
use rayon::prelude::*;

impl Blockchain {
    pub(in crate::blockchain) async fn handle_headers(&self, headers: Vec<Arc<Block>>) {
        if headers.is_empty() {
            return;
        }

        let Some(context) = &self.system_context else {
            return;
        };

        let header_cache = context.header_cache();
        let store_cache = context.store_cache();
        let settings = context.settings();
        let current_height = context.ledger().current_height();
        if header_cache
            .last()
            .is_some_and(|header| header.index() < current_height)
        {
            header_cache.remove_up_to(current_height);
        }
        let header_height = header_cache
            .last()
            .map_or(current_height, |header| header.index())
            .max(current_height);

        // Collect the contiguous run that extends the header chain. Each header
        // is the predecessor of the next one, so the whole run can be verified
        // before any of it enters the cache.
        let mut run: Vec<Header> = Vec::with_capacity(headers.len());
        for block in headers {
            let header = block.header.clone();
            let index = header.index();
            let expected = run
                .last()
                .map_or(header_height, neo_protocol::payloads::Header::index)
                .saturating_add(1);
            // Headers already known are skipped; a gap waits for the missing ones.
            if index < expected {
                continue;
            }
            if index > expected {
                break;
            }
            run.push(header);
        }
        if run.is_empty() {
            return;
        }

        let started = std::time::Instant::now();
        // Witness verification is one signature check per header and does not
        // depend on its neighbours for v0 headers, so v0 runs are spread over
        // the thread pool outside the async Tokio actor worker.
        let cached_prev = header_cache.last();
        if cached_prev.is_none() {
            tracing::debug!(
                target: "neo",
                index = run[0].index(),
                "header_cache empty, falling back to full verification"
            );
        }
        let header_cache_for_verify = Arc::clone(&header_cache);
        let has_non_v0 = run.iter().any(|header| header.version() != 0);
        if has_non_v0 {
            // Version-1 headers omit their verification script on steady-state
            // blocks and resolve `prev_prev` (NextConsensus transitions) plus
            // the script-carrying ancestor via `HeaderCache`. Verify in order
            // and insert each verified header immediately so subsequent v1
            // headers in the same batch can resolve their cached ancestors.
            let verify_result = tokio::task::spawn_blocking(move || {
                let settings_ref = settings.as_ref();
                let (fee_height, exec_fee_factor) =
                    neo_execution::ledger::header_witness_fee_params(
                        store_cache.data_cache(),
                        settings_ref,
                    );
                let mut prev = cached_prev;
                for header in run {
                    let ok = match &prev {
                        Some(previous) => {
                            neo_execution::ledger::verify_header_after_with_fee_and_cache(
                                previous,
                                &header,
                                settings_ref,
                                &store_cache,
                                Some(header_cache_for_verify.as_ref()),
                                fee_height,
                                exec_fee_factor,
                            )
                        }
                        None => neo_execution::ledger::verify_header(
                            &header,
                            settings_ref,
                            &store_cache,
                        ),
                    };
                    if !ok || !header_cache_for_verify.add(header.clone()) {
                        break;
                    }
                    prev = Some(header);
                }
            })
            .await;
            if let Err(error) = verify_result {
                tracing::warn!(target: "neo", %error, "header verification task failed");
                return;
            }
            self.pipeline_perf.headers(started.elapsed());
            return;
        }
        let (run, verified) = match tokio::task::spawn_blocking(move || {
            let settings_ref = settings.as_ref();
            let (fee_height, exec_fee_factor) = neo_execution::ledger::header_witness_fee_params(
                store_cache.data_cache(),
                settings_ref,
            );
            let verified: Vec<bool> = run
                .par_iter()
                .enumerate()
                .map(|(position, header)| match position.checked_sub(1) {
                    Some(previous) => {
                        neo_execution::ledger::verify_header_after_with_fee_and_cache(
                            &run[previous],
                            header,
                            settings_ref,
                            &store_cache,
                            Some(header_cache_for_verify.as_ref()),
                            fee_height,
                            exec_fee_factor,
                        )
                    }
                    None => match &cached_prev {
                        Some(previous) => {
                            neo_execution::ledger::verify_header_after_with_fee_and_cache(
                                previous,
                                header,
                                settings_ref,
                                &store_cache,
                                Some(header_cache_for_verify.as_ref()),
                                fee_height,
                                exec_fee_factor,
                            )
                        }
                        None => {
                            neo_execution::ledger::verify_header(header, settings_ref, &store_cache)
                        }
                    },
                })
                .collect();
            (run, verified)
        })
        .await
        {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(target: "neo", %error, "header verification task failed");
                return;
            }
        };
        self.pipeline_perf.headers(started.elapsed());

        // The chain only grows up to the first header that failed, exactly as
        // if the run had been verified one header at a time.
        for (header, ok) in run.into_iter().zip(verified) {
            if !ok || !header_cache.add(header) {
                break;
            }
        }
    }

    pub(in crate::blockchain) async fn handle_import(&self, import: Import) {
        let Import {
            block: _,
            blocks,
            verify,
            reply,
        } = import;
        let Some(context) = &self.system_context else {
            tracing::debug!(target: "neo", "import requested before system context attached");
            if let Some(tx) = reply {
                let _ = tx.send(ImportResult::failed(None, ImportError::SystemUnavailable));
            }
            return;
        };

        let settings = context.settings();
        let mut current_height = {
            let store_cache = context.store_cache();
            LedgerContract::new()
                .current_index(&store_cache)
                .unwrap_or_else(|_| context.ledger().current_height())
        };

        // The reported result must never run ahead of the durable store: a block
        // only becomes the "last committed block" after persistence succeeded.
        let mut last_committed: Option<Arc<Block>> = None;
        let mut failure: Option<ImportError> = None;
        let mut imported_in_slice = 0usize;
        for block in blocks {
            let index = block.index();
            match classify_import_block(current_height, index) {
                ImportDisposition::AlreadySeen => continue,
                ImportDisposition::FutureGap => {
                    tracing::warn!(
                        target: "neo",
                        expected = current_height.saturating_add(1),
                        actual = index,
                        "import block out of sequence"
                    );
                    failure = Some(ImportError::FutureGap {
                        index,
                        expected: current_height.saturating_add(1),
                    });
                    break;
                }
                ImportDisposition::NextExpected => {}
            }

            // Body integrity and optional full verification are CPU/store-heavy;
            // offload onto Tokio's blocking pool so the actor scheduler stays live.
            let verify_block = verify;
            let block_for_verify = Arc::clone(&block);
            let settings_for_verify = Arc::clone(&settings);
            let context_for_verify = Arc::clone(context);
            let verify_outcome = tokio::task::spawn_blocking(move || {
                let payload_block =
                    neo_execution::ledger::verify_execution_block_integrity(&block_for_verify)
                        .map_err(|error| error.to_string())?;
                if verify_block {
                    let store_cache = context_for_verify.store_cache();
                    if !neo_execution::ledger::verify_block(
                        &payload_block,
                        settings_for_verify.as_ref(),
                        &store_cache,
                    ) {
                        return Ok(false);
                    }
                }
                Ok::<bool, String>(true)
            })
            .await;

            match verify_outcome {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    tracing::warn!(
                        target: "neo",
                        height = index,
                        "import block failed verification"
                    );
                    failure = Some(ImportError::VerificationFailure { index });
                    break;
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        target: "neo",
                        height = index,
                        %error,
                        "import block failed body integrity check"
                    );
                    failure = Some(ImportError::VerificationFailure { index });
                    break;
                }
                Err(error) => {
                    tracing::warn!(
                        target: "neo",
                        height = index,
                        %error,
                        "import block verification task failed"
                    );
                    failure = Some(ImportError::VerificationFailure { index });
                    break;
                }
            }

            if !self.persist_block_via_system(&block).await {
                tracing::warn!(
                    target: "neo",
                    height = index,
                    "stopping import after block persist failure"
                );
                failure = Some(ImportError::PersistenceFailure { index });
                break;
            }

            // Durable commit confirmed: only now may the import advance.
            last_committed = Some(Arc::clone(&block));
            self.handle_persist_completed(PersistCompleted {
                block: block.clone(),
            })
            .await;
            current_height = index;
            imported_in_slice += 1;
            if imported_in_slice.is_multiple_of(16) {
                tokio::task::yield_now().await;
            }
        }

        let result = match (last_committed, failure) {
            (block, Some(error)) => ImportResult::failed(block, error),
            (Some(block), None) => ImportResult::succeeded(block),
            // Every requested block was already present: nothing new to report.
            (None, None) => ImportResult::failed(None, ImportError::AlreadyComplete),
        };

        if let Some(tx) = reply {
            let _ = tx.send(result);
        }
    }
}
