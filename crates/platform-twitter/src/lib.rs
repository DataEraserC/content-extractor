//! Twitter / X — `x.com` and `twitter.com` tweets and videos.
//!
//! One tweet URL (`/<user>/status/<id>`) may be a text/photo post or carry a
//! video; the URL cannot say which, so both extractors advertise the same
//! pattern and tie on specificity. The caller picks explicitly, exactly as with
//! xiaohongshu notes and wmpvp posts.
//!
//! ## Why credentials are `none` on both extractors
//!
//! The content layer reads public tweet JSON from FxEmbed's FxTwitter API and
//! downloads media from `video.twimg.com` / `pbs.twimg.com`. Neither endpoint
//! consumes X's session cookies, and sending an X cookie jar to a third-party
//! API would leak it. The platform still advertises `manual` and `browser`
//! login so a stored X credential can be managed by the account pool, but the
//! extractors deliberately declare `none` and never attach it.
//!
//! There is no headless X login here: X gates its web login behind its own
//! risk checks, and its session cookies rotate. Importing a cookie file or
//! reading them from a signed-in browser are the honest methods.

use std::sync::Arc;

use serde_json::Value;

use extractor_core::ambient::Ambient;
use extractor_core::content::{ContentKind, CredentialUse, ExtractorInfo};
use extractor_core::cookies;
use extractor_core::error::Result;
use extractor_core::model::{ChannelInfo, MethodInfo, MethodKind};
use extractor_core::provider::{require_method, Challenge, CheckOutcome, Provider};

/// Twitter / X (`x.com`, `twitter.com`) provider.
pub struct Twitter;

impl Twitter {
    /// Construct a boxed provider for the registry.
    #[allow(clippy::new_ret_no_self)]
    pub fn new() -> Arc<dyn Provider> {
        Arc::new(Self)
    }
}

impl Default for Twitter {
    fn default() -> Self {
        Self
    }
}

impl Provider for Twitter {
    fn extractors(&self) -> Vec<ExtractorInfo> {
        vec![
            ExtractorInfo::new(
                "twitter.tweet",
                "twitter",
                "Twitter/X 推文",
                ContentKind::Post,
                vec!["/status/"],
                CredentialUse::None,
            )
            .with_metadata_keys(vec![
                "tweet_id",
                "author_handle",
                "author_id",
                "author_avatar",
                "text",
                "word_count",
                "description",
                "images",
                "image_count",
                "thumbnail",
                "like_count",
                "reply_count",
                "retweet_count",
                "quote_count",
                "bookmark_count",
                "view_count",
                "lang",
                "possibly_sensitive",
                "quoted_tweet_id",
                "poll",
            ]),
            ExtractorInfo::new(
                "twitter.video",
                "twitter",
                "Twitter/X 视频",
                ContentKind::Video,
                vec!["/status/"],
                CredentialUse::None,
            )
            .with_metadata_keys(vec![
                "tweet_id",
                "author_handle",
                "author_id",
                "author_avatar",
                "text",
                "description",
                "duration",
                "width",
                "height",
                "video_url",
                "video_urls",
                "video_formats",
                "thumbnail",
                "like_count",
                "reply_count",
                "retweet_count",
                "quote_count",
                "bookmark_count",
                "view_count",
                "lang",
                "possibly_sensitive",
                "quoted_tweet_id",
            ]),
        ]
    }

    fn info(&self) -> ChannelInfo {
        ChannelInfo {
            id: "twitter",
            name: "Twitter / X",
            hosts: vec!["x.com", "twitter.com"],
            cookie_domain: "x.com",
            login_url: "https://x.com/",
            methods: vec![
                MethodInfo::live("manual", "手动导入 Cookie", MethodKind::Import),
                MethodInfo::live("browser", "从浏览器读取", MethodKind::Browser),
                MethodInfo::reserved("qr", "扫码登录", MethodKind::Qr),
                MethodInfo::reserved("sms", "短信验证码登录", MethodKind::Credential),
                MethodInfo::reserved("password", "账号密码登录", MethodKind::Credential),
            ],
        }
    }

    fn start(
        &self,
        method: &str,
        _params: &Value,
        _ambient: Ambient,
    ) -> Result<(Challenge, Value)> {
        require_method(&self.info(), method)?;
        // `manual` / `browser` are completed by the host (cookie import or a
        // local browser read), not by a headless wire conversation here.
        Err(extractor_core::provider::unsupported(&self.info(), method))
    }

    fn check(&self, cookies_text: &str) -> Result<CheckOutcome> {
        // `auth_token` is the signed-in session cookie; device cookies alone
        // are anonymous. Only the cookie name is inspected.
        let logged_in = cookies::parse_netscape(cookies_text)
            .iter()
            .any(|cookie| cookie.name == "auth_token");
        Ok(CheckOutcome {
            logged_in,
            identity: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_content_kinds_are_advertised_for_the_same_url_shape() {
        let extractors = Twitter.extractors();
        let url = "https://x.com/Minazuki_650000/status/2134911558639911021/video/1";
        let matching: Vec<&str> = extractors
            .iter()
            .filter(|e| e.suggests(url))
            .map(|e| e.id)
            .collect();
        assert_eq!(matching, vec!["twitter.tweet", "twitter.video"]);
        assert_eq!(extractors[0].specificity(), extractors[1].specificity());
        assert!(extractors.iter().all(|e| !e.uses_credentials()));
    }

    #[test]
    fn legacy_twitter_domain_and_mobile_subdomain_match_the_same_pattern() {
        let extractors = Twitter.extractors();
        let url = "https://mobile.twitter.com/user/status/1234567890";
        assert!(extractors.iter().all(|e| e.suggests(url)));
    }

    #[test]
    fn no_headless_login_is_offered_and_qr_is_reserved() {
        let info = Twitter.info();
        let qr = info.methods.iter().find(|m| m.id == "qr").unwrap();
        assert!(!qr.implemented);
        assert_eq!(info.methods.iter().filter(|m| m.implemented).count(), 2);
        assert!(info.hosts.contains(&"twitter.com"));
        assert!(info.hosts.contains(&"x.com"));
    }

    #[test]
    fn check_needs_the_auth_token_cookie() {
        let jar = "x.com\tTRUE\t/\tTRUE\t0\tct0\tdevice-only\n";
        assert!(!Twitter.check(jar).unwrap().logged_in);
        let jar = "x.com\tTRUE\t/\tTRUE\t0\tauth_token\tsession-value\n";
        assert!(Twitter.check(jar).unwrap().logged_in);
    }
}
