; For two distinct lines of the same sold code, compare movement order
; with (sale_id, line_id). Integers are event positions in a trace.
; Assume increasing, uncached sequences and no manual changes to ids.
(set-logic QF_LIA)
(declare-const lockA Int)
(declare-const lockB Int)
(declare-const lineA Int)
(declare-const lineB Int)
(declare-const saleA Int)
(declare-const saleB Int)
(declare-const moveA Int)
(declare-const moveB Int)
(declare-const endA Int)
(declare-const endB Int)
(declare-const shopA Int)
(declare-const shopB Int)
(assert (and (> lockA 0) (> lockB 0)))
(assert (< lockA saleA lineA moveA endA))
(assert (< lockB saleB lineB moveB endB))
(assert (distinct lineA lineB))
(assert (distinct moveA moveB))

; SAVE_SALE orders movements by line id. Different vouchers of the
; same shop hold its sale counter from allocation through commit.
(assert (=> (= saleA saleB) (and (= shopA shopB)
                                (= (< lineA lineB) (< moveA moveB)))))
(assert (=> (and (= shopA shopB) (distinct saleA saleB))
            (or (< endA lockB) (< endB lockA))))
(define-fun changesOrder () Bool
    (xor (< moveA moveB)
         (or (< saleA saleB) (and (= saleA saleB) (< lineA lineB)))))

(echo "a pair whose order would change in one shop")
(push)
(assert (= shopA shopB))
(assert changesOrder)
(check-sat)
(pop)
(echo "different shops can finish in a different order")
(push)
(assert (distinct shopA shopB))
(assert changesOrder)
(check-sat)
(get-value (saleA saleB moveA moveB))
(pop)

; In a strict total order on visible lines, the global zero-based rank
; counts later movements in its partition plus those in other partitions.
; A partition is all direct lines, or the pack lines from one shop.
(declare-const localRank Int)
(declare-const others Int)
(declare-const n Int)
(echo "a global top N line outside its partition's first N")
(push)
(assert (and (> n 0) (>= others 0) (>= localRank n)))
(assert (< (+ localRank others) n))
(check-sat)
(pop)

(declare-const holderA Int)
(declare-const holderB Int)
(declare-const edit Int)
; A line can be left out by the old query even with valid locking.
; Sell A as a pack, unlink it, and sell B under its own code.
(echo "an older movement missed by both the current holder and the sold code")
(push)
(assert (= shopA shopB))
(assert (< endA edit lockB))
(assert (= holderA 1))
(assert (= holderB 2))
(declare-const code Int)
(assert (= code 2))
(assert (not (or (= holderA code) (= holderA holderB))))
(check-sat)
(pop)

; first_sold folds the minimum id of each visible day into a running
; minimum. For an arbitrary visible sale, either its day was already
; visited or the next daily minimum includes it. Check the induction step.
(declare-const prior Int)
(declare-const nextDay Int)
(declare-const visible Int)
(define-fun cutoff () Int (ite (< prior nextDay) prior nextDay))
(echo "a visible sale excluded by folding in another day")
(push)
(assert (or (<= prior visible) (<= nextDay visible)))
(assert (> cutoff visible))
(check-sat)
(pop)

; An earlier business date doesn't imply an earlier entry. The second
; sale could have arrived offline, even for the same code and shop.
(echo "a visible sale missed by taking only the oldest day")
(push)
(declare-const dayA Int)
(declare-const dayB Int)
(declare-const since Int)
(assert (<= since dayB))
(assert (< dayB dayA))
(assert (< saleA saleB))
(assert (= holderA holderB))
(check-sat)
(pop)

; With old sales, merge the 300 most recently entered live lines with
; imported lines by day. For any imported line, its zero-based rank
; after the stable merge is the sum of its ranks against each input.
(declare-const oldAhead Int)
(declare-const liveAhead Int)
(assert (>= oldAhead 0))
(assert (<= 0 liveAhead 300))
(echo "an imported line dropped by LIMIT 30 that belongs in the merged 30")
(push)
(assert (>= oldAhead 30))
(assert (< (+ oldAhead liveAhead) 30))
(check-sat)
(pop)

; Consider one live line and two groups entered afterwards. Each
; group is homogeneous by day. Assume no imported lines or other sales.
(declare-const late Int)
(declare-const sameDay Int)
(assert (>= late 0))
(assert (>= sameDay 0))
(define-fun rankByEntry () Int (+ late sameDay))
(define-fun rankByDay () Int sameDay)
(echo "a top-30 live line by day outside the 300 last entered")
(push)
(assert (<= rankByEntry 300))
(assert (< rankByDay 30))
(assert (>= rankByEntry 300))
(check-sat)
(get-value (late sameDay))
(pop)

; SAVE_SALE writes one movement per line, using the stored stock code
; when present. Count matches for any one otherwise visible line.
(declare-const requested Int)
(declare-const sold Int)
(declare-const stock Int)
(declare-const packed Bool)
(define-fun moved () Int (ite packed stock sold))
(define-fun direct () Bool (and (= moved requested) (not packed)))
(define-fun pack () Bool (and (= sold requested) packed))
(echo "a missing, duplicated or unrelated line in the two branches")
(push)
(assert (distinct (+ (ite direct 1 0) (ite pack 1 0))
                  (ite (= sold requested) 1 0)))
(check-sat)
(pop)
(echo "a movement for a piece can be a sale of a different code")
(push)
(assert (= moved requested))
(assert (and (> requested 0) (> sold 0)))
(assert (distinct sold requested))
(check-sat)
(get-value (requested sold packed))
(pop)
