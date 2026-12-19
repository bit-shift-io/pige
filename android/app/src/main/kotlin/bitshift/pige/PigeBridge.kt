package bitshift.pige

// Adapted from qlaunch (bitshift, MIT).
import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.app.Activity
import android.net.Uri
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.provider.Settings
import android.util.Log
import androidx.core.content.FileProvider
import org.json.JSONArray
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import java.io.File
import java.lang.ref.WeakReference
import java.util.concurrent.TimeUnit

// Everything the Rust core asks the OS for. Rust owns all data and logic; this
// class only answers questions and performs OS actions. Methods are `@JvmStatic`
// so Rust finds them as static methods on `bitshift/pige/PigeBridge`.
object PigeBridge {
    /// WorkManager's minimum periodic interval. Changing the sync interval in
    /// settings calls [scheduleSync] to replace this work.
    private const val MIN_SYNC_MINUTES = 15
    private const val WORK_NAME = "pige-sync"
    private const val LEAVE_WORK_NAME = "pige-sync-after-leaving"
    private const val PREFS = "pige-sync"
    private const val KEY_SYNC_MINUTES = "scheduled-minutes"
    /// Long enough for the in-app sync, cut off when the app went to the
    /// background, to fail and release its sync lease first.
    private const val LEAVE_DELAY_SECONDS = 15L

    /// Set from [scheduleSync] / [cancelSync]: whether the user wants mail
    /// synced in the background at all.
    @Volatile
    private var backgroundSyncEnabled = false

    private var appContext: Context? = null
    // A weak reference avoids retaining a destroyed Activity across recreation.
    private var activityRef: WeakReference<Activity>? = null

    /// Install the application context. Background sync is scheduled by Rust
    /// from the persisted settings after the core initializes (see
    /// `nativeInit`), not from a hardcoded default here.
    @JvmStatic
    fun install(context: Context) {
        appContext = context.applicationContext
    }

    /// Remember the foreground Activity that owns Google's consent UI. Called
    /// from `MainActivity.onCreate`; cleared from `onDestroy`.
    @JvmStatic
    fun installActivity(activity: Activity) {
        activityRef = WeakReference(activity)
    }

    @JvmStatic
    fun clearActivity(activity: Activity) {
        if (activityRef?.get() === activity) {
            activityRef = null
        }
    }

    /// Worker entry point: installs the context without re-enqueueing the
    /// periodic work from inside its own run.
    @JvmStatic
    fun installForWorker(context: Context) {
        install(context)
    }

    @JvmStatic
    fun getAppContext(): Context =
        appContext ?: throw IllegalStateException("PigeBridge.install was not called")

    /// The app's private files directory, where Rust keeps `pige.db` and the
    /// encrypted credential files.
    @JvmStatic
    fun dataDir(): String = getAppContext().filesDir.absolutePath

    /// The app's private cache directory, where Rust keeps downloaded
    /// attachment bytes.
    @JvmStatic
    fun cacheDir(): String = getAppContext().cacheDir.absolutePath

    /// The app-private directory holding `pige.json`.
    @JvmStatic
    fun configDir(): String = File(getAppContext().filesDir, "config").absolutePath

    /// Whether this install holds "All files access" (`MANAGE_EXTERNAL_STORAGE`).
    /// Android attributes a Downloads file to the install that wrote it, so a
    /// reflash hides an earlier install's backups from the scoped MediaStore
    /// query until this is granted.
    @JvmStatic
    fun hasAllFilesAccess(): Boolean = Environment.isExternalStorageManager()

    /// Opens the system "All files access" screen for this app. There is no
    /// result: when the user grants it and returns, Restore is checked again.
    @JvmStatic
    fun requestAllFilesAccess() {
        val context = getAppContext()
        val perApp = Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION)
            .setData(Uri.parse("package:${context.packageName}"))
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        try {
            context.startActivity(perApp)
        } catch (e: Exception) {
            // Some builds only expose the global list, not the per-app page.
            context.startActivity(
                Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            )
        }
    }

    private fun downloadsCollection(): Uri =
        MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)

    /// Writes a config backup into the shared Downloads collection, visible in
    /// Files and any other app. The name is validated by Rust before it gets
    /// here. MediaStore needs no storage permission for the app's own files.
    @JvmStatic
    fun writeBackup(fileName: String, body: String) {
        val resolver = getAppContext().contentResolver
        val collection = downloadsCollection()
        resolver.delete(
            collection,
            "${MediaStore.Downloads.DISPLAY_NAME} = ?",
            arrayOf(fileName),
        )
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, fileName)
            put(MediaStore.Downloads.MIME_TYPE, "application/json")
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = resolver.insert(collection, values) ?: error("Could not create $fileName")
        try {
            resolver.openOutputStream(uri)?.use { it.write(body.toByteArray(Charsets.UTF_8)) }
                ?: error("Could not write $fileName")
            values.clear()
            values.put(MediaStore.Downloads.IS_PENDING, 0)
            resolver.update(uri, values, null, null)
        } catch (error: Exception) {
            resolver.delete(uri, null, null)
            throw error
        }
    }

    /// The names of this app's config backups in Downloads, as a JSON array.
    /// Rust filters the names to the exact backup shape and sorts them.
    @JvmStatic
    fun listBackups(): String {
        val resolver = getAppContext().contentResolver
        val names = JSONArray()
        resolver.query(
            downloadsCollection(),
            arrayOf(MediaStore.Downloads.DISPLAY_NAME),
            "${MediaStore.Downloads.DISPLAY_NAME} LIKE ?",
            arrayOf("pige-backup-%"),
            null,
        )?.use { cursor ->
            val index = cursor.getColumnIndexOrThrow(MediaStore.Downloads.DISPLAY_NAME)
            while (cursor.moveToNext()) names.put(cursor.getString(index))
        }
        return names.toString()
    }

    /// Reads one config backup back as text. Throws if it is not there.
    @JvmStatic
    fun readBackup(fileName: String): String {
        val resolver = getAppContext().contentResolver
        val collection = downloadsCollection()
        resolver.query(
            collection,
            arrayOf(MediaStore.Downloads._ID),
            "${MediaStore.Downloads.DISPLAY_NAME} = ?",
            arrayOf(fileName),
            null,
        )?.use { cursor ->
            if (cursor.moveToFirst()) {
                val id = cursor.getLong(cursor.getColumnIndexOrThrow(MediaStore.Downloads._ID))
                val uri = ContentUris.withAppendedId(collection, id)
                resolver.openInputStream(uri)?.use { stream ->
                    return stream.readBytes().toString(Charsets.UTF_8)
                }
            }
        }
        error("No backup named $fileName")
    }

    @JvmStatic
    fun getPassword(account: String): String? =
        CredentialStore.get(getAppContext(), account)

    @JvmStatic
    fun setPassword(account: String, secret: String) {
        CredentialStore.set(getAppContext(), account, secret)
    }

    @JvmStatic
    fun deletePassword(account: String) {
        CredentialStore.delete(getAppContext(), account)
    }

    @JvmStatic
    fun openUrl(url: String) {
        val context = getAppContext()
        context.startActivity(
            Intent(Intent.ACTION_VIEW, Uri.parse(url))
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        )
    }

    /// Launch Google Identity Services consent for one Rust attempt. The scopes
    /// arrive as a JSON array; `serverClientId` is empty unless the optional
    /// server-side offline exchange is configured. The validated result returns
    /// through `GoogleAuthorization.nativeResult`.
    @JvmStatic
    fun launchGoogleAuthorization(attempt: String, scopesJson: String, serverClientId: String) {
        val activity = activityRef?.get()
        if (activity == null) {
            GoogleAuthorization.reportFailure(attempt)
            return
        }
        val scopes = try {
            val array = JSONArray(scopesJson)
            List(array.length()) { array.getString(it) }
        } catch (error: Exception) {
            Log.w("pige", "invalid Google scope payload", error)
            GoogleAuthorization.reportFailure(attempt)
            return
        }
        GoogleAuthorization.authorize(
            activity,
            attempt,
            scopes,
            serverClientId.ifBlank { null },
        )
    }

    /// Dismiss the consent UI bound to one attempt, if it is still open.
    @JvmStatic
    fun cancelGoogleAuthorization(attempt: String) {
        GoogleAuthorization.cancel(attempt)
    }

    @JvmStatic
    fun openFile(path: String) {
        val context = getAppContext()
        val uri = FileProvider.getUriForFile(
            context,
            "${context.packageName}.fileprovider",
            File(path),
        )
        val mimeType = context.contentResolver.getType(uri) ?: "application/octet-stream"
        context.startActivity(
            Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, mimeType)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        )
    }

    // SAF document pickers for attachment saves. Rust owns all save state;
    // the bridge only launches the system UI, echoes the request id back with
    // the picked target, and writes the bytes Rust sends in one call. Targets
    // are never stored.

    private const val REQUEST_CREATE_DOCUMENT = 4101
    private const val REQUEST_OPEN_DOCUMENT_TREE = 4102

    private var pendingCreateRequest: String? = null
    private var pendingTreeRequest: String? = null

    private fun normalizeMime(mimeType: String): String =
        mimeType.substringBefore(';').trim().ifBlank { "application/octet-stream" }

    /// Launch the SAF create-document picker for one attachment. The request
    /// id is echoed back through [nativeAttachmentResult] with the picked
    /// target, or null when the user cancels or no activity is showing.
    @JvmStatic
    fun requestCreateDocument(request: String, fileName: String, mimeType: String) {
        val activity = activityRef?.get()
        if (activity == null) {
            Log.w("pige", "attachment save requested with no foreground activity")
            nativeAttachmentResult(request, null)
            return
        }
        activity.runOnUiThread {
            pendingCreateRequest = request
            val intent = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = normalizeMime(mimeType)
                putExtra(Intent.EXTRA_TITLE, fileName)
            }
            activity.startActivityForResult(intent, REQUEST_CREATE_DOCUMENT)
        }
    }

    /// Launch the SAF open-document-tree picker for Save all.
    @JvmStatic
    fun requestOpenDocumentTree(request: String) {
        val activity = activityRef?.get()
        if (activity == null) {
            Log.w("pige", "Save all requested with no foreground activity")
            nativeAttachmentResult(request, null)
            return
        }
        activity.runOnUiThread {
            pendingTreeRequest = request
            activity.startActivityForResult(
                Intent(Intent.ACTION_OPEN_DOCUMENT_TREE),
                REQUEST_OPEN_DOCUMENT_TREE,
            )
        }
    }

    /// The SAF picker returned. Answers exactly the pending request; a result
    /// for a superseded dialog is dropped. Returns true when this code owned
    /// the request code so `MainActivity` stops forwarding it.
    @JvmStatic
    fun onAttachmentActivityResult(requestCode: Int, resultCode: Int, data: Intent?): Boolean {
        val request = when (requestCode) {
            REQUEST_CREATE_DOCUMENT -> pendingCreateRequest.also { pendingCreateRequest = null }
            REQUEST_OPEN_DOCUMENT_TREE -> pendingTreeRequest.also { pendingTreeRequest = null }
            else -> return false
        }
        if (request == null) {
            Log.w("pige", "attachment picker result without a pending request")
            return true
        }
        val uri = if (resultCode == Activity.RESULT_OK) data?.data else null
        nativeAttachmentResult(request, uri?.toString())
        return true
    }

    /// Write attachment bytes to a SAF target in one call. A create-document
    /// target is written in place (truncating, so picking an existing file
    /// overwrites it, matching desktop Save-as). A tree target receives a
    /// document named `name`, replacing an existing child of the same name so
    /// Save all overwrites instead of creating duplicates.
    @JvmStatic
    fun writeAttachment(uri: String, name: String, mimeType: String, bytes: ByteArray) {
        val resolver = getAppContext().contentResolver
        val parsed = Uri.parse(uri)
        val target = if (DocumentsContract.isTreeUri(parsed)) {
            val treeDocumentId = DocumentsContract.getTreeDocumentId(parsed)
            val parent = DocumentsContract.buildDocumentUriUsingTree(parsed, treeDocumentId)
            val children = DocumentsContract.buildChildDocumentsUriUsingTree(parsed, treeDocumentId)
            val existing = resolver.query(
                children,
                arrayOf(
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                ),
                null,
                null,
                null,
            )?.use { cursor ->
                val idIndex = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
                val nameIndex = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DISPLAY_NAME)
                var found: Uri? = null
                while (cursor.moveToNext() && found == null) {
                    if (cursor.getString(nameIndex) == name) {
                        found = DocumentsContract.buildDocumentUriUsingTree(parsed, cursor.getString(idIndex))
                    }
                }
                found
            }
            existing ?: DocumentsContract.createDocument(
                resolver,
                parent,
                normalizeMime(mimeType),
                name,
            ) ?: error("Could not create $name in the chosen folder")
        } else {
            parsed
        }
        resolver.openOutputStream(target)?.use { stream -> stream.write(bytes) }
            ?: error("Could not write $name")
    }


    @JvmStatic
    fun notify(account: String, thread: String, sender: String, subject: String) {
        NotificationPoster.post(getAppContext(), account, thread, sender, subject)
    }

    /// Replace the unique periodic sync with one that runs every `minutes`
    /// (clamped to WorkManager's 15-minute minimum) while connected.
    @JvmStatic
    fun scheduleSync(minutes: Int) {
        backgroundSyncEnabled = true
        val interval = minutes.coerceAtLeast(MIN_SYNC_MINUTES).toLong()
        val request = PeriodicWorkRequestBuilder<SyncWorker>(interval, TimeUnit.MINUTES)
            .setConstraints(
                Constraints.Builder()
                    .setRequiredNetworkType(NetworkType.CONNECTED)
                    .build()
            )
            .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, 1, TimeUnit.MINUTES)
            .build()
        // Re-registering the same schedule on every launch with UPDATE replaced
        // the job underneath a running worker, which WorkManager then stopped
        // mid-sync. Only an interval change updates; otherwise KEEP is a no-op.
        val prefs = getAppContext().getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        val policy = if (prefs.getLong(KEY_SYNC_MINUTES, -1L) == interval) {
            ExistingPeriodicWorkPolicy.KEEP
        } else {
            ExistingPeriodicWorkPolicy.UPDATE
        }
        WorkManager.getInstance(getAppContext()).enqueueUniquePeriodicWork(
            WORK_NAME,
            policy,
            request,
        )
        prefs.edit().putLong(KEY_SYNC_MINUTES, interval).apply()
    }

    /// Called when the app leaves the screen: finish syncing (and warming
    /// message bodies) in a one-off maintenance run instead of waiting up to
    /// the periodic interval. Repeated calls keep the one already queued.
    @JvmStatic
    fun syncAfterLeaving() {
        if (!backgroundSyncEnabled) return
        val request = OneTimeWorkRequestBuilder<SyncWorker>()
            .setInitialDelay(LEAVE_DELAY_SECONDS, TimeUnit.SECONDS)
            .setConstraints(
                Constraints.Builder()
                    .setRequiredNetworkType(NetworkType.CONNECTED)
                    .build()
            )
            .build()
        try {
            WorkManager.getInstance(getAppContext()).enqueueUniqueWork(
                LEAVE_WORK_NAME,
                ExistingWorkPolicy.KEEP,
                request,
            )
        } catch (error: IllegalStateException) {
            Log.w("pige", "could not queue the leave-app sync", error)
        }
    }

    /// Cancel the unique periodic sync, for when the user turns background sync
    /// off. Safe to call when no work is enqueued.
    @JvmStatic
    fun cancelSync() {
        backgroundSyncEnabled = false
        getAppContext().getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit().remove(KEY_SYNC_MINUTES).apply()
        WorkManager.getInstance(getAppContext()).cancelUniqueWork(WORK_NAME)
        WorkManager.getInstance(getAppContext()).cancelUniqueWork(LEAVE_WORK_NAME)
    }

    /// Ask the Rust maintenance slice to stop at its next page boundary. The
    /// last committed contact/history checkpoint stays durable, so a stopped
    /// worker never corrupts local state and the next run resumes.
    @JvmStatic
    fun cancelMaintenance() {
        try {
            nativeCancelMaintenance()
        } catch (_: UnsatisfiedLinkError) {
            // WorkManager can call onStopped before doWork has loaded the native
            // library on a cold start. There is no native slice to stop then.
        }
    }

    @JvmStatic
    private external fun nativeCancelMaintenance()

    // Implemented in the Rust JNI bridge (`jni.rs`). The update loop pairs the
    // echoed request id with the dialog that asked for it; an unknown or
    // superseded request is dropped there.
    @JvmStatic
    private external fun nativeAttachmentResult(request: String, uri: String?)
}
