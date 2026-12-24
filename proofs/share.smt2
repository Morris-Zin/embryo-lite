; What sharing money promises, proved for whole numbers of any size. Run: z3 proofs/share.smt2
; Each part asks for a case that breaks a promise. "unsat" means that there is none.
;
; The program divides 128-bit numbers and rounds down, as `div` does here for numbers that
; are not negative. src/proofs.rs proves that nothing overflows on the way.

(declare-const total Int)
(declare-const whole Int)
(declare-const part Int)
(declare-const less Int)
(assert (and (>= total 0) (> whole 0) (<= 0 less part whole)))
(define-fun share ((p Int)) Int (div (* total p) whole))

(echo "a share is never below nothing")
(push) (assert (< (share part) 0)) (check-sat) (pop)

(echo "a share is never more than the total")
(push) (assert (> (share part) total)) (check-sat) (pop)

(echo "the whole gets everything, and nothing gets nothing")
(push)
(assert (or (not (= (div (* total whole) whole) total)) (not (= (div (* total 0) whole) 0))))
(check-sat)
(pop)

; A return pays share(returned before + now) - share(returned before). So it is never
; negative, and all returns of a line together pay back exactly the line.
(echo "a larger part never gets less")
(push) (assert (< (share part) (share less))) (check-sat) (pop)

(echo "rounding down keeps less than one cent back")
(push)
(assert (or (> (* (share part) whole) (* total part))
            (>= (- (* total part) (* (share part) whole)) whole)))
(check-sat)
(pop)

; `allocate` gives every line its share, rounded down. What is then left over is what the
; remainders add up to, divided by the whole. `lines` is how many lines have a remainder, and
; each remainder is below `whole`. One cent for each of the first `left` of them must be
; enough, and must not reach a line without a remainder.
(declare-const lines Int)
(declare-const remainders Int)
(declare-const left Int)
(assert (>= lines 0))
(assert (<= 0 remainders (* lines (- whole 1))))
(assert (= (* left whole) remainders))
(echo "leftover cents are never negative, and never more than the lines that lost some")
(push) (assert (or (< left 0) (> left lines))) (check-sat) (pop)
