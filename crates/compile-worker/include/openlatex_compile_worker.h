#ifndef OPENLATEX_COMPILE_WORKER_H
#define OPENLATEX_COMPILE_WORKER_H
#include <stddef.h>
#include <stdint.h>

typedef struct OLWorker OLWorker;
typedef struct { uint8_t *data; size_t length; } OLWorkerBuffer;


/* The service owns each handle. Cancel may run concurrently with stage/run;
 * destroy requires both to have finished. Every returned buffer, including
 * empty/error buffers, is released exactly once with ol_worker_buffer_free.
 * Request JSON is untrusted. Source/job/context paths are supplied only by
 * the authenticated sandboxed Swift service, never forwarded from a request.
 */
OLWorker *ol_worker_create(void);
void ol_worker_destroy(OLWorker *worker);
void ol_worker_cancel(const OLWorker *worker);
void ol_worker_buffer_free(OLWorkerBuffer value);
OLWorkerBuffer ol_worker_validate(const uint8_t *request, size_t request_length);
OLWorkerBuffer ol_worker_stage(const OLWorker *worker, const uint8_t *request, size_t request_length,
    const uint8_t *source_path, size_t source_length, const uint8_t *job_path, size_t job_length);
OLWorkerBuffer ol_worker_run(const OLWorker *worker, const uint8_t *request, size_t request_length,
    const uint8_t *trusted_context, size_t context_length);
OLWorkerBuffer ol_worker_artifact_take(const OLWorker *worker, size_t index);
#endif
