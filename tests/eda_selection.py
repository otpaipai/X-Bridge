"""Independent checks of live selection identity and in-memory pixel references."""
from summarize import require

ACTIONS=('pick','extend','right','in','fit','clear','clear')


def insert(labels):
    index=labels.index('in')
    labels[index:index]=ACTIONS


def check(rows):
    # Before the selection sequence the view is fitted, fully expanded,
    # and has no selection. The first tile is near the center of the view.
    observed=[s for s in rows if 'selected' in s]
    require(len(observed)==len(rows) and rows,'selection state was not recorded')
    start=next((i for i,r in enumerate(rows) if r['action']=='pick'),-1)
    require(start>0 and tuple(r['action'] for r in rows[start:start+7])==ACTIONS,
            'missing selection trajectory')
    for i,s in enumerate(rows):
        stage=i-start
        expected=1 if stage==0 else 48 if 1<=stage<=4 else 0
        # count from geGetSelectedSet, expected array members, central tile
        require(s['selected']==[expected,expected,int(expected!=0)],'wrong selection identity')
        if stage in (0,1,5):
            require(s['changed_pixels']>=256 and s['first_us']>0,'missing selection change')
        if stage==6:
            require(s['changed_pixels']==0,'empty clear left a visual change')
        if stage in (0,1,4,5,6):
            require(s.get('selection_ref')=={0:2,1:3,4:3,5:1,6:1}[stage],
                    ('selection restoration',stage,s.get('selection_ref')))
        else:
            require('selection_ref' not in s,'unexpected selection reference')
