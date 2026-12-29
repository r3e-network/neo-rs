use super::*;

#[test]
fn test_rate_limiter_allows_requests_within_limit() {
    let config = RateLimitConfig {
        max_rps: 10,
        burst: 10,
    };
    let limiter = GovernorRateLimiter::new(config);
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    // Should allow burst requests
    for _ in 0..10 {
        assert!(limiter.check(ip).is_allowed());
    }
}

#[test]
fn ipv4_mapped_ipv6_shares_throttle_and_quota_with_ipv4() {
    let limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 1,
    });
    let v4: IpAddr = "203.0.113.5".parse().unwrap();
    let v4_mapped: IpAddr = "::ffff:203.0.113.5".parse().unwrap();

    limiter.throttle_ip(v4_mapped, 30_000);
    assert!(limiter.is_ip_throttled(&v4));
    assert!(limiter.is_ip_throttled(&v4_mapped));
    assert!(limiter.check(v4).is_blocked());
    assert!(limiter.release_ip(&v4));
    assert!(!limiter.is_ip_throttled(&v4_mapped));

    assert!(limiter.check(v4_mapped).is_allowed());
    assert!(limiter.check(v4).is_blocked());
}

#[test]
fn test_rate_limiter_blocks_after_burst() {
    // Use a very low rate to ensure blocking happens quickly
    let config = RateLimitConfig {
        max_rps: 1,
        burst: 2,
    };
    let limiter = GovernorRateLimiter::new(config);
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    // First two requests should be allowed (burst=2)
    assert!(limiter.check(ip).is_allowed());
    assert!(limiter.check(ip).is_allowed());

    // Third request should be blocked (burst exhausted, rate is 1/sec)
    let result = limiter.check(ip);
    assert!(
        result.is_blocked(),
        "Expected blocked after burst exhausted, got {result:?}"
    );
}

#[test]
fn test_rate_limiter_disabled_when_zero() {
    let config = RateLimitConfig {
        max_rps: 0,
        burst: 0,
    };
    let limiter = GovernorRateLimiter::new(config);
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    // Should always allow when disabled
    for _ in 0..1000 {
        assert!(limiter.check(ip).is_allowed());
    }
    assert_eq!(limiter.check(ip), RateLimitCheckResult::Disabled);
}

#[test]
fn test_disabled_limiter_does_not_track_ips() {
    let limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 0,
        burst: 0,
    });
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    assert_eq!(limiter.check(ip), RateLimitCheckResult::Disabled);
    assert_eq!(limiter.tracked_ips(), 0);
}

#[test]
fn test_rate_limiter_tracks_different_ips() {
    let config = RateLimitConfig {
        max_rps: 5,
        burst: 5,
    };
    let limiter = GovernorRateLimiter::new(config);
    let ip1: IpAddr = "127.0.0.1".parse().unwrap();
    let ip2: IpAddr = "192.168.1.1".parse().unwrap();

    // Exhaust ip1's burst
    for _ in 0..5 {
        let _ = limiter.check(ip1);
    }

    // ip2 should still have its full burst
    for _ in 0..5 {
        assert!(limiter.check(ip2).is_allowed());
    }
}

#[test]
fn test_cleanup_removes_stale_tracked_ips_after_entry_limit() {
    let limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 10,
        burst: 10,
    });
    let stale_at = Instant::now()
        .checked_sub(Duration::from_secs(11 * 60))
        .unwrap();
    for index in 0..=4096u32 {
        let ip = IpAddr::from([
            10,
            ((index >> 16) & 0xff) as u8,
            ((index >> 8) & 0xff) as u8,
            (index & 0xff) as u8,
        ]);
        limiter.last_access.insert(ip, stale_at);
    }

    let active_ip = IpAddr::from([192, 0, 2, 1]);
    assert_eq!(limiter.check(active_ip), RateLimitCheckResult::Allowed);

    assert_eq!(limiter.tracked_ips(), 1);
}

fn address(index: u32) -> IpAddr {
    IpAddr::from([
        10,
        ((index >> 16) & 0xff) as u8,
        ((index >> 8) & 0xff) as u8,
        (index & 0xff) as u8,
    ])
}

#[test]
fn test_addresses_past_the_hard_cap_drop_the_least_recently_used() {
    // One token per second: a bucket that was used stays unrefilled.
    let limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 2,
    });
    let limited = IpAddr::from([198, 51, 100, 1]);
    assert!(limiter.check(limited).is_allowed());
    assert!(limiter.check(limited).is_allowed());
    assert!(limiter.check(limited).is_blocked());

    // Four times the sweep threshold, none of them stale.
    let recently = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
    for index in 0..=16384u32 {
        limiter.last_access.insert(
            address(index),
            recently + Duration::from_millis(index.into()),
        );
    }
    limiter.last_access.insert(limited, recently);

    let newcomer = IpAddr::from([192, 0, 2, 1]);
    assert_eq!(limiter.check(newcomer), RateLimitCheckResult::Allowed);

    // The newcomer is tracked after the trim; the oldest addresses are not.
    assert_eq!(limiter.tracked_ips(), 4097);
    assert!(!limiter.last_access.contains_key(&limited));
    assert!(!limiter.last_access.contains_key(&address(0)));
    assert!(limiter.last_access.contains_key(&address(16384)));
    // Forgetting an address does not refill its bucket.
    assert!(limiter.check(limited).is_blocked());

    // The trim runs at most once a second, so more new addresses raise
    // the count past the cap until the next one.
    for index in 16385..=25000u32 {
        limiter
            .last_access
            .insert(address(index), Instant::now() + Duration::from_millis(10));
    }
    assert_eq!(limiter.check(newcomer), RateLimitCheckResult::Allowed);
    assert!(limiter.tracked_ips() > 4096 + 1);
}

#[test]
fn test_per_method_rate_limiting_expensive() {
    let config = RateLimitConfig {
        max_rps: 100,
        burst: 100,
    };
    let limiter = GovernorRateLimiter::new(config.clone());
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    // Expensive method should have lower limits
    let expensive_config = limiter.tier_config(RateLimitTier::Expensive).unwrap();
    assert!(expensive_config.max_rps < config.max_rps);

    // Should be able to make fewer expensive requests than standard
    let mut allowed_expensive = 0;
    for _ in 0..100 {
        if limiter.check_for_method(ip, "invokefunction").is_allowed() {
            allowed_expensive += 1;
        } else {
            break;
        }
    }
    assert!(allowed_expensive < 100);
}

#[test]
fn test_per_method_rate_limiting_cheap() {
    let config = RateLimitConfig {
        max_rps: 50,
        burst: 50,
    };
    let limiter = GovernorRateLimiter::new(config.clone());
    let _ip: IpAddr = "127.0.0.1".parse().unwrap();

    // Cheap method should have higher limits
    let cheap_config = limiter.tier_config(RateLimitTier::Cheap).unwrap();
    assert!(cheap_config.max_rps >= config.max_rps);

    // Verify cheap method is categorized correctly
    assert_eq!(
        RateLimitTier::from_method("getblockcount"),
        RateLimitTier::Cheap
    );
    assert_eq!(
        RateLimitTier::from_method("getversion"),
        RateLimitTier::Cheap
    );
}

#[test]
fn test_scaled_zero_tier_blocks_when_limiter_enabled() {
    let limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 1,
        burst: 1,
    });
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    assert_eq!(
        limiter.check_for_method(ip, "sendrawtransaction"),
        RateLimitCheckResult::Blocked
    );
    assert!(limiter.is_enabled());
}

#[test]
fn test_rate_limit_tier_categorization() {
    assert_eq!(
        RateLimitTier::from_method("getblockcount"),
        RateLimitTier::Cheap
    );
    assert_eq!(
        RateLimitTier::from_method("getversion"),
        RateLimitTier::Cheap
    );
    assert_eq!(
        RateLimitTier::from_method("invokefunction"),
        RateLimitTier::Expensive
    );
    assert_eq!(
        RateLimitTier::from_method("invokescript"),
        RateLimitTier::Expensive
    );
    assert_eq!(
        RateLimitTier::from_method("sendrawtransaction"),
        RateLimitTier::Write
    );
    assert_eq!(
        RateLimitTier::from_method("getblock"),
        RateLimitTier::Standard
    );
    assert_eq!(
        RateLimitTier::from_method("gettransaction"),
        RateLimitTier::Standard
    );
    assert_eq!(
        RateLimitTier::from_method("getproof"),
        RateLimitTier::Expensive
    );
    assert_eq!(
        RateLimitTier::from_method("getstateroot"),
        RateLimitTier::Standard
    );
}

#[test]
fn test_check_required_with_method() {
    let config = RateLimitConfig {
        max_rps: 10,
        burst: 10,
    };
    let limiter = GovernorRateLimiter::new(config);
    let ip: IpAddr = "127.0.0.1".parse().unwrap();

    // Test with specific method
    let result = limiter.check_required(ip, Some("invokefunction"));
    assert!(result.is_allowed() || result == RateLimitCheckResult::Disabled);

    // Test without method (uses standard tier)
    let result = limiter.check_required(ip, None);
    assert!(result.is_allowed() || result == RateLimitCheckResult::Disabled);
}

#[test]
fn test_is_enabled() {
    let enabled_limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 10,
        burst: 10,
    });
    assert!(enabled_limiter.is_enabled());

    let disabled_limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 0,
        burst: 0,
    });
    assert!(!disabled_limiter.is_enabled());
}

#[test]
fn test_rate_limit_check_result_methods() {
    assert!(RateLimitCheckResult::Allowed.is_allowed());
    assert!(!RateLimitCheckResult::Allowed.is_blocked());

    assert!(!RateLimitCheckResult::Blocked.is_allowed());
    assert!(RateLimitCheckResult::Blocked.is_blocked());

    assert!(RateLimitCheckResult::Disabled.is_allowed());
    assert!(!RateLimitCheckResult::Disabled.is_blocked());
}

#[test]
fn test_builder_pattern() {
    let limiter = RateLimiterBuilder::new(RateLimitConfig {
        max_rps: 100,
        burst: 200,
    })
    .with_tier_config(
        RateLimitTier::Expensive,
        RateLimitConfig {
            max_rps: 5,
            burst: 10,
        },
    )
    .build();

    let expensive_config = limiter.tier_config(RateLimitTier::Expensive).unwrap();
    assert_eq!(expensive_config.max_rps, 5);
    assert_eq!(expensive_config.burst, 10);
}

#[test]
fn dynamic_cost_multiplier_throttle_ip_and_top_flooders() {
    let limiter = GovernorRateLimiter::new(RateLimitConfig {
        max_rps: 100,
        burst: 10,
    });
    let attacker: IpAddr = "198.51.100.77".parse().unwrap();
    let bystander: IpAddr = "203.0.113.5".parse().unwrap();

    // Raising cost multiplier to 5 consumes 5 tokens per Standard call (2 calls drain burst 10).
    assert_eq!(limiter.set_cost_multiplier(99), 10); // clamped to 10
    assert_eq!(limiter.set_cost_multiplier(5), 5);
    assert!(
        limiter
            .check_with_tier(attacker, RateLimitTier::Standard)
            .is_allowed()
    );
    assert!(
        limiter
            .check_with_tier(attacker, RateLimitTier::Standard)
            .is_allowed()
    );
    assert!(
        limiter
            .check_with_tier(attacker, RateLimitTier::Standard)
            .is_blocked()
    );

    // Cheap tier remains exempt from multiplier inflation.
    assert!(
        limiter
            .check_with_tier(bystander, RateLimitTier::Cheap)
            .is_allowed()
    );

    // Explicit per-IP throttle blocks even Cheap tier immediately and releases cleanly.
    let _ = limiter.throttle_ip(attacker, 60_000);
    assert!(limiter.is_ip_throttled(&attacker));
    assert_eq!(limiter.active_throttled_ip_count(), 1);
    assert!(
        limiter
            .check_with_tier(attacker, RateLimitTier::Cheap)
            .is_blocked()
    );
    assert!(limiter.blocked_total() >= 2);
    let top = limiter.top_flooding_ips(5);
    assert_eq!(top[0].0, attacker);
    assert!(top[0].1 >= 2);

    assert!(limiter.release_ip(&attacker));
    assert!(!limiter.is_ip_throttled(&attacker));
    assert_eq!(limiter.active_throttled_ip_count(), 0);
}

#[test]
fn test_throttled_ip_count_stays_accurate_under_concurrency() {
    let limiter = std::sync::Arc::new(GovernorRateLimiter::new(RateLimitConfig::default()));
    let handles: Vec<_> = (0..8u8)
        .map(|tid| {
            let limiter = std::sync::Arc::clone(&limiter);
            std::thread::spawn(move || {
                for i in 0..200u8 {
                    let ip = IpAddr::from([198, 51, tid, i]);
                    let _ = limiter.throttle_ip(ip, 60_000);
                    let _ = limiter.throttle_ip(ip, 120_000);
                    assert!(limiter.is_ip_throttled(&ip));
                    assert!(limiter.release_ip(&ip));
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("thread join");
    }
    let sentinel = IpAddr::from([203, 0, 113, 9]);
    let _ = limiter.throttle_ip(sentinel, 60_000);
    assert!(limiter.is_ip_throttled(&sentinel));
    assert_eq!(limiter.active_throttled_ip_count(), 1);
    assert!(limiter.release_ip(&sentinel));
    assert_eq!(limiter.active_throttled_ip_count(), 0);
}
