package runtime

import (
	"context"

	runtimev1alpha1 "go.wasmcloud.dev/runtime-operator/v2/api/runtime/v1alpha1"
	runtimev2 "go.wasmcloud.dev/runtime-operator/v2/pkg/rpc/wasmcloud/runtime/v2"
	"k8s.io/client-go/util/workqueue"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/reconcile"
)

type startWorkerKey struct{}
type startBudgetKey struct{}
type startPassKey struct{}

// startPass carries what a pass holding a start slot learned from the host to
// the conditions after Placement.
type startPass struct {
	// started is the host's answer to a start this pass sent, when it says the
	// workload is running or has completed.
	started *runtimev2.WorkloadStatus
}

func needsStart(obj client.Object) bool {
	w, ok := obj.(*runtimev1alpha1.Workload)
	return ok && w.DeletionTimestamp.IsZero() && w.Status.HostID != "" && w.Status.WorkloadID == ""
}

// routeStarts marks which controller owns a pass. withHostBudget filters its
// requests, and placement requires this marker before sending a start RPC.
func (r *WorkloadReconciler) routeStarts(next reconcile.Reconciler, start bool) reconcile.Reconciler {
	return reconcile.Func(func(ctx context.Context, req reconcile.Request) (reconcile.Result, error) {
		return next.Reconcile(context.WithValue(ctx, startWorkerKey{}, start), req)
	})
}

// namespaceQueue rotates namespaces while preserving FIFO order within each.
// The workqueue owns synchronization, deduplication and in-flight tracking.
type namespaceQueue struct {
	namespaces []string
	requests   map[string][]reconcile.Request
	length     int
}

func (q *namespaceQueue) Touch(reconcile.Request) {}
func (q *namespaceQueue) Len() int                { return q.length }

func (q *namespaceQueue) Push(req reconcile.Request) {
	if q.requests == nil {
		q.requests = make(map[string][]reconcile.Request)
	}
	if len(q.requests[req.Namespace]) == 0 {
		q.namespaces = append(q.namespaces, req.Namespace)
	}
	q.requests[req.Namespace] = append(q.requests[req.Namespace], req)
	q.length++
}

func (q *namespaceQueue) Pop() reconcile.Request {
	ns := q.namespaces[0]
	q.namespaces[0] = ""
	q.namespaces = q.namespaces[1:]
	requests := q.requests[ns]
	req := requests[0]
	requests[0] = reconcile.Request{}
	if len(requests) == 1 {
		delete(q.requests, ns)
	} else {
		q.requests[ns] = requests[1:]
		q.namespaces = append(q.namespaces, ns)
	}
	q.length--
	return req
}

func newStartQueue(name string, limiter workqueue.TypedRateLimiter[reconcile.Request]) workqueue.TypedRateLimitingInterface[reconcile.Request] {
	queue := workqueue.NewTypedWithConfig(workqueue.TypedQueueConfig[reconcile.Request]{Name: name, Queue: &namespaceQueue{}})
	delaying := workqueue.NewTypedDelayingQueueWithConfig(workqueue.TypedDelayingQueueConfig[reconcile.Request]{Name: name, Queue: queue})
	return workqueue.NewTypedRateLimitingQueueWithConfig(limiter, workqueue.TypedRateLimitingQueueConfig[reconcile.Request]{Name: name, DelayingQueue: delaying})
}
