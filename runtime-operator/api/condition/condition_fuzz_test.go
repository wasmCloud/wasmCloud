package condition

import (
	"testing"

	corev1 "k8s.io/api/core/v1"
)

// FuzzSetConditions verifies SetConditions never panics and upholds two
// invariants under arbitrary inputs:
//  1. GetCondition always returns the type that was set.
//  2. Calling SetConditions twice with the same Type never grows the slice
//     beyond one entry for that type (dedup).
func FuzzSetConditions(f *testing.F) {
	f.Add("Ready", "True", "Available", "all good", "False")
	f.Add("", "", "", "", "")
	f.Add("Sync", "False", "ReconcileError", "something went wrong", "True")
	f.Add("HostSelection", "Unknown", "", "", "True")
	f.Add("很长的类型名", "True", "Reason", "message with unicode 🎉", "Unknown")

	f.Fuzz(func(t *testing.T, condType, status1, reason, message, status2 string) {
		s := &ConditionedStatus{}

		s.SetConditions(Condition{
			Type:    ConditionType(condType),
			Status:  corev1.ConditionStatus(status1),
			Reason:  ConditionReason(reason),
			Message: message,
		})

		// Invariant 1: GetCondition returns the type we set.
		got := s.GetCondition(ConditionType(condType))
		if got.Type != ConditionType(condType) {
			t.Errorf("GetCondition returned type %q, want %q", got.Type, condType)
		}
		if len(s.Conditions) != 1 {
			t.Errorf("expected 1 condition after first SetConditions, got %d", len(s.Conditions))
		}

		// Invariant 2: a second call with the same type must not grow the slice.
		s.SetConditions(Condition{
			Type:   ConditionType(condType),
			Status: corev1.ConditionStatus(status2),
		})
		count := 0
		for _, c := range s.Conditions {
			if c.Type == ConditionType(condType) {
				count++
			}
		}
		if count > 1 {
			t.Errorf("found %d entries for type %q after second SetConditions, want at most 1", count, condType)
		}
	})
}

// FuzzAllTrue verifies AllTrue holds exactly when every queried condition is
// True and no two of them were observed at different generations, across
// arbitrary condition types, statuses, and ObservedGenerations. AllTrue reports
// ErrAllTrue's verdict, so checking one checks both.
func FuzzAllTrue(f *testing.F) {
	f.Add("Ready", "True", int64(0), "Sync", "True", int64(0))
	f.Add("Ready", "False", int64(0), "Sync", "Unknown", int64(0))
	f.Add("", "", int64(0), "", "", int64(0))
	// Matching non-zero generations must be AllTrue.
	f.Add("Ready", "True", int64(5), "Sync", "True", int64(5))
	// With mismatched non-zero generations AllTrue must be false, even
	// though both statuses are True.
	f.Add("Ready", "True", int64(1), "Sync", "True", int64(2))
	// One condition tracks generation, the other does not (0 means untracked).
	f.Add("Ready", "True", int64(3), "Sync", "True", int64(0))

	f.Fuzz(func(t *testing.T, ct1, st1 string, gen1 int64, ct2, st2 string, gen2 int64) {
		s := &ConditionedStatus{}
		s.SetConditions(
			Condition{
				Type:               ConditionType(ct1),
				Status:             corev1.ConditionStatus(st1),
				ObservedGeneration: gen1,
			},
			Condition{
				Type:               ConditionType(ct2),
				Status:             corev1.ConditionStatus(st2),
				ObservedGeneration: gen2,
			},
		)

		// Reading the conditions back covers equal types, where the second
		// condition replaced the first.
		c1 := s.GetCondition(ConditionType(ct1))
		c2 := s.GetCondition(ConditionType(ct2))
		bothTrue := c1.Status == ConditionTrue && c2.Status == ConditionTrue
		sameGeneration := c1.ObservedGeneration == 0 || c2.ObservedGeneration == 0 ||
			c1.ObservedGeneration == c2.ObservedGeneration

		if got, want := s.AllTrue(c1.Type, c2.Type), bothTrue && sameGeneration; got != want {
			t.Errorf("AllTrue=%v, want %v for %+v and %+v", got, want, c1, c2)
		}
	})
}

// FuzzAnyUnknown verifies AnyUnknown is true exactly when at least one of the
// queried conditions has Unknown status.
func FuzzAnyUnknown(f *testing.F) {
	f.Add("Ready", "Unknown", "Sync", "True")
	f.Add("", "", "", "")
	f.Add("X", "False", "Y", "Unknown")
	f.Add("X", "False", "Y", "True")
	// Equal types: the second condition replaces the first.
	f.Add("X", "Unknown", "X", "True")

	f.Fuzz(func(t *testing.T, ct1, st1, ct2, st2 string) {
		s := &ConditionedStatus{}
		s.SetConditions(
			Condition{Type: ConditionType(ct1), Status: corev1.ConditionStatus(st1)},
			Condition{Type: ConditionType(ct2), Status: corev1.ConditionStatus(st2)},
		)

		// Reading the conditions back covers equal types, where the second
		// condition replaced the first.
		c1 := s.GetCondition(ConditionType(ct1))
		c2 := s.GetCondition(ConditionType(ct2))
		want := c1.Status == ConditionUnknown || c2.Status == ConditionUnknown
		if got := s.AnyUnknown(c1.Type, c2.Type); got != want {
			t.Errorf("AnyUnknown=%v, want %v for %+v and %+v", got, want, c1, c2)
		}
	})
}

// FuzzConditionedStatusEqual verifies Equal is reflexive, symmetric, and
// correctly distinguishes statuses built from different inputs.
func FuzzConditionedStatusEqual(f *testing.F) {
	// Identical inputs → Equal must be true.
	f.Add("Ready", "True", "reason", "msg", "Ready", "True", "reason", "msg")
	f.Add("", "", "", "", "", "", "", "")
	// Differing status → Equal must be false.
	f.Add("Ready", "True", "reason", "msg", "Ready", "False", "reason", "msg")
	// Differing type → Equal must be false.
	f.Add("Ready", "True", "reason", "msg", "Sync", "True", "reason", "msg")

	f.Fuzz(func(t *testing.T, ct1, st1, reason1, msg1, ct2, st2, reason2, msg2 string) {
		c1 := Condition{
			Type:    ConditionType(ct1),
			Status:  corev1.ConditionStatus(st1),
			Reason:  ConditionReason(reason1),
			Message: msg1,
		}
		c2 := Condition{
			Type:    ConditionType(ct2),
			Status:  corev1.ConditionStatus(st2),
			Reason:  ConditionReason(reason2),
			Message: msg2,
		}

		s1 := NewConditionedStatus(c1)
		s2 := NewConditionedStatus(c2)

		if !s1.Equal(s1) {
			t.Error("Equal is not reflexive")
		}
		if s1.Equal(s2) != s2.Equal(s1) {
			t.Error("Equal is not symmetric")
		}
		if got, want := s1.Equal(s2), c1.Equal(c2); got != want {
			t.Errorf("ConditionedStatus.Equal=%v but Condition.Equal=%v for %+v and %+v", got, want, c1, c2)
		}
	})
}
