apiVersion: chainsaw.kyverno.io/v1alpha1
kind: Test
metadata:
  name: <test-name>
spec:
  description: |
    <description: one sentence stating the security claim this test verifies>
  steps:
    - name: <step-name>
      try:
        - apply:
            file: ../../fixtures/<fixture>.yaml
            expect:
              - check:
                  ($error != null): true
                  (contains($stderr, '<expected-rejecter-text>')): true
      catch:
        - events: {}
      finally:
        - delete:
            ref:
              apiVersion: v1
              kind: <Kind>
              name: <name>
              namespace: <ns>
            expect:
              - check:
                  ($error != null): true
