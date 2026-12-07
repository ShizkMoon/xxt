//! 课程级 4 秒间隔与 `workEnc`/`openc`/`enc` 缓存的三条验收测试（D9、PRD §4）。
//!
//! 时间一律由调用方传入 `Instant`，所以策略可以离线断言「4 秒差多少」而不用真睡。
//! 唯一会真发请求的是 `Session` 那一层，用脚本化 `FakeTransport` 数请求次数。

use std::time::{Duration, Instant};

use xxt_proto::model::{Course, CoursePageKeys};
use xxt_proto::session::cache::{CourseKey, CoursePageCache, COURSE_PAGE_MIN_INTERVAL};
use xxt_proto::session::Session;
use xxt_proto::transport::{FakeTransport, Response};

const COURSE_PAGE_BODY: &str =
    include_str!("../../../tests/fixtures/pages/mooc1_visit_stucoursemiddle.html");

fn course(courseid: &str, clazzid: &str) -> Course {
    Course {
        name: "高等数学(二)".to_owned(),
        teacher: "张老师".to_owned(),
        courseid: courseid.to_owned(),
        clazzid: clazzid.to_owned(),
        cpi: "123456789".to_owned(),
    }
}

fn page_response() -> Response {
    Response {
        status: 200,
        location: None,
        body: COURSE_PAGE_BODY.to_owned(),
        set_cookies: Vec::new(),
    }
}

/// 同一门课两次课程页请求至少隔 4 秒；过了 4 秒立刻放行，不多等。
#[test]
fn same_course_page_requests_wait_four_seconds() {
    assert_eq!(COURSE_PAGE_MIN_INTERVAL, Duration::from_secs(4));

    let mut cache = CoursePageCache::default();
    let key = CourseKey::of(&course("23456789", "1122334"));
    let t0 = Instant::now();

    // 没请求过：不等待。
    assert_eq!(cache.wait(&key, t0), Duration::ZERO);

    cache.remember(
        key.clone(),
        CoursePageKeys {
            work_enc: "we-8f3a91c2".to_owned(),
            openc: "107".to_owned(),
            page_enc: "pe-5b7c0d11".to_owned(),
        },
        t0,
    );

    assert_eq!(
        cache.wait(&key, t0),
        Duration::from_secs(4),
        "刚打完要等满 4s"
    );
    assert_eq!(
        cache.wait(&key, t0 + Duration::from_secs(1)),
        Duration::from_secs(3),
        "过了 1 秒还差 3 秒"
    );
    assert_eq!(
        cache.wait(&key, t0 + Duration::from_secs(4)),
        Duration::ZERO,
        "满 4 秒就放行"
    );
    // 时钟回退（monotonic 理论上不出现，跨进程记的时间戳可能）不能让 saturating_sub 溢出成大数。
    assert_eq!(
        cache.wait(&key, t0 - Duration::from_secs(10)),
        Duration::from_secs(4)
    );
}

/// 缓存命中就不再打课程页：作业列表 + 详情页只用一次 `stucoursemiddle`。
#[tokio::test]
async fn work_enc_hit_does_not_refetch_course_page() {
    let transport = FakeTransport::new(vec![page_response()]);
    let mut session = Session::new(transport);
    let course = course("23456789", "1122334");

    let first = session
        .course_page(&course)
        .await
        .expect("第一次课程页应拿到签名");
    let second = session
        .course_page(&course)
        .await
        .expect("第二次课程页应命中缓存");

    assert_eq!(first, second);
    let requests = session.transport().requests();
    assert_eq!(requests.len(), 1, "命中缓存不该再发请求");
    assert!(
        requests[0].url.contains("stucoursemiddle"),
        "只应打课程中间页，实际：{}",
        requests[0].url
    );
    let query: Vec<(&str, &str)> = requests[0]
        .query
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert!(query.contains(&("courseid", "23456789")));
    assert!(query.contains(&("clazzid", "1122334")));
}

/// 缓存按（课程, 班级）分键：另一门课必须自己打一次，而且不背上一门课的 4 秒计时。
#[tokio::test]
async fn course_page_cache_is_not_shared_across_courses() {
    let transport = FakeTransport::new(vec![page_response(), page_response()]);
    let mut session = Session::new(transport);
    let math = course("23456789", "1122334");
    let physics = course("23456790", "1122335");

    let math_keys = session.course_page(&math).await.expect("数学课签名");
    let physics_keys = session.course_page(&physics).await.expect("物理课签名");
    assert_eq!(math_keys, physics_keys, "两门课的签名是各自页面里的值");

    let requests = session.transport().requests();
    assert_eq!(requests.len(), 2, "两门课各打一次课程页");
    let course_ids: Vec<&str> = requests[0]
        .query
        .iter()
        .chain(requests[1].query.iter())
        .filter(|(key, _)| key == "courseid")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(course_ids, ["23456789", "23456790"]);

    // 计时各自独立：物理课的请求不能让数学课多等，数学课的时间戳也算不到物理课头上。
    let mut cache = CoursePageCache::default();
    let t0 = Instant::now();
    let keys = math_keys.clone();
    cache.remember(CourseKey::of(&math), keys.clone(), t0);
    cache.remember(CourseKey::of(&physics), keys, t0 + Duration::from_secs(2));
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.wait(&CourseKey::of(&math), t0 + Duration::from_secs(2)),
        Duration::from_secs(2)
    );
    assert_eq!(
        cache.wait(&CourseKey::of(&physics), t0 + Duration::from_secs(2)),
        Duration::from_secs(4),
        "物理课晚 2 秒打，就晚 2 秒放行"
    );

    // 一门课的签名被服务端拒掉只丢它自己。
    cache.invalidate(&CourseKey::of(&math));
    assert_eq!(cache.len(), 1);
    assert!(cache.get(&CourseKey::of(&physics)).is_some());
}
