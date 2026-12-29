//! 面向界面的高层仓库：按当前连接与账号读取命令面。

package com.shizkmoon.xxt.data

import com.shizkmoon.xxt.util.ServerUrl
import kotlinx.serialization.json.JsonElement
import okhttp3.OkHttpClient

class XxtRepository(
    private val store: AppStore,
    private val okHttp: OkHttpClient,
) {
    @Volatile
    private var cachedConnection: Connection? = null

    @Volatile
    private var cachedApi: XxtApi? = null

    @Synchronized
    private fun api(): XxtApi {
        val connection = store.state.value.connection
            ?: throw ApiException("Auth", "尚未连接服务器。")
        if (cachedConnection !== connection || cachedApi == null) {
            cachedApi = XxtApi(ServerUrl.normalize(connection.serverUrl), connection.apiKey, okHttp)
            cachedConnection = connection
        }
        return cachedApi!!
    }

    private fun profileId(): Long =
        store.state.value.profileId ?: throw ApiException("ProfileRequired", "尚未选择账号。")

    suspend fun accountStatus(probe: Boolean = false): AccountStatus = api().accountStatus(probe)

    suspend fun courseListAll(): List<CourseRow> = api().courseListAll(profileId())

    suspend fun checkinList(courseId: String, classId: String): CheckinFetch =
        api().checkinList(profileId(), courseId, classId)

    suspend fun checkinAnswer(courseId: String, classId: String, activeId: String): CheckinAnswer =
        api().checkinAnswer(profileId(), courseId, classId, activeId)

    suspend fun getLocation(): CheckinLocation? = api().getLocation(profileId())

    suspend fun saveLocation(latitude: Double, longitude: Double, address: String): CheckinLocation =
        api().saveLocation(profileId(), latitude, longitude, address)

    suspend fun listRuns(): List<RunJob> = api().listRuns(profileId())

    suspend fun startStudy(courseId: String, classId: String): StudyOutcome =
        api().startStudy(profileId(), courseId, classId)

    suspend fun pauseStudy(runId: String?): List<RunJob> = api().pauseStudy(profileId(), runId)

    suspend fun resumeRun(runId: String): RunJob = api().resumeRun(profileId(), runId)

    suspend fun eventsWait(after: Long?, waitSeconds: Int): EventsPage =
        api().eventsWait(profileId(), after, waitSeconds)

    suspend fun captchaPending(runId: String? = null): List<ChallengePending> =
        api().captchaPending(profileId(), runId).challenges

    suspend fun captchaAnswer(challengeId: String, answer: JsonElement): ChallengeResult =
        api().captchaAnswer(profileId(), challengeId, answer)

    suspend fun fetchBlob(sha256: String): ByteArray = api().fetchBlob(profileId(), sha256)
}
