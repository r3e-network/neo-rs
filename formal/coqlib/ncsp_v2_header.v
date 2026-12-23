(* NCSP v2 header reconstruction invariants.
   Indices are implicit and increase by one. An empty block contributes the
   zero Merkle root. A window whose previous hash equals the parent hash stays
   linked. This is a specification of the reconstruction rules, not a
   translation of the Rust encoder. *)

From Coq Require Import List Arith.
Import ListNotations.

Record header := {
  h_index : nat;
  h_prev : nat;
  h_merkle : nat;
  h_tx_count : nat
}.

Definition empty_merkle (count merkle : nat) : Prop :=
  count = 0 -> merkle = 0.

Fixpoint indices_from (start : nat) (headers : list header) : Prop :=
  match headers with
  | [] => True
  | h :: rest => h_index h = start /\ indices_from (S start) rest
  end.

Fixpoint linked (parent : nat) (headers : list header) : Prop :=
  match headers with
  | [] => True
  | h :: rest => h_prev h = parent /\ linked (h_index h) rest
  end.

Lemma indices_from_cons :
  forall start h rest,
    indices_from start (h :: rest) <->
    h_index h = start /\ indices_from (S start) rest.
Proof.
  intros. simpl. tauto.
Qed.

Theorem empty_block_zero_merkle :
  forall count merkle,
    empty_merkle count merkle -> count = 0 -> merkle = 0.
Proof.
  intros count merkle Hempty Hcount.
  apply Hempty. exact Hcount.
Qed.

Theorem linked_window_stays_linked :
  forall parent headers,
    linked parent headers ->
    match headers with
    | [] => True
    | h :: rest => h_prev h = parent /\ linked (h_index h) rest
    end.
Proof.
  intros parent headers H.
  destruct headers as [| h rest]; simpl in *; auto.
Qed.
